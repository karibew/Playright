# Phase 3 Specification — macOS Native `WKWebView` Dual-Engine (`v0.3`)

**Milestone Target**: Add a native macOS WebKit engine (`playright-webkit`, written in Swift 6) plugged into `playrightd` via the `BrowserEngine` trait—enabling **zero-download Safari/iOS WebKit E2E testing**, ultra-low Apple Silicon Unified Memory footprint, and one-command cross-engine visual diffing (`--engine both`).

Prerequisites: [ARCHITECTURE.md](../../ARCHITECTURE.md), [Phase 1 Spec](phase-1-core-daemon-and-agent-cli.md), and [Phase 2 Spec](phase-2-e2e-test-runner-and-recorder.md).

---

## 1. Rationale: Why Native `WKWebView` Is an Unfair Advantage on macOS

Playwright's WebKit build ships a ~350–450 MB custom GTK/Mac port that still sits outside the system shared library cache and spins up heavy independent helper trees.

On macOS:
1. **`WebKit.framework`, JavaScriptCore, and Metal are already resident** in the macOS `dyld` shared cache—shared across Safari, Mail, and system apps at zero extra disk cost.
2. **Unified Memory + Metal Snapshot Compositing**: `WKWebView.takeSnapshot` composites directly on Apple Silicon GPUs without CPU readback bottlenecks.
3. **True Safari Compatibility**: Running `--engine webkit` exercises the exact same rendering engine, font rasterizer, CSS grid/backdrop-filter rules, and Safari storage rules that iOS and macOS Safari users hit in production.

---

## 2. Engine Abstraction Contract (`crates/playright-engine`)

All daemon intelligence—Hot/Cold hibernation, SoM badge rendering, YIQ visual diffing, smart settle orchestration, telemetry deltas, action batching, and `@playright/test` server-side assertions—interacts strictly through the `BrowserEngine` trait so Chromium and WebKit behave uniformly:

```rust
#[async_trait]
pub trait BrowserEngine: Send + Sync {
    fn kind(&self) -> EngineKind;
    fn capabilities(&self) -> EngineCapabilities;

    async fn health_check(&self) -> Result<EngineHealth, EngineError>;

    async fn create_context(&self, opts: ContextOptions) -> Result<Box<dyn EngineContext>, EngineError>;
    async fn shutdown(&self) -> Result<(), EngineError>;
}

#[async_trait]
pub trait EngineContext: Send + Sync {
    fn context_id(&self) -> &str;
    async fn new_page(&self, viewport: ViewportConfig) -> Result<Box<dyn EnginePage>, EngineError>;
    async fn set_cookies(&self, cookies: Vec<CookieRecord>) -> Result<(), EngineError>;
    async fn get_cookies(&self) -> Result<Vec<CookieRecord>, EngineError>;
    async fn add_init_script(&self, script: &str) -> Result<(), EngineError>;
    async fn set_extra_headers(&self, headers: BTreeMap<String, String>) -> Result<(), EngineError>;
    async fn dispose(&self) -> Result<(), EngineError>;
}

#[async_trait]
pub trait EnginePage: Send + Sync {
    fn page_id(&self) -> &str;
    async fn navigate(&self, url: &str, timeout_ms: u64) -> Result<NavigationOutcome, EngineError>;
    async fn go_back(&self) -> Result<Option<String>, EngineError>;
    async fn go_forward(&self) -> Result<Option<String>, EngineError>;
    async fn reload(&self) -> Result<(), EngineError>;
    async fn set_viewport(&self, viewport: ViewportConfig) -> Result<(), EngineError>;
    async fn set_lifecycle_state(&self, state: LifecycleState) -> Result<(), EngineError>; // Active | Frozen

    async fn eval_json(&self, script: &str, await_promise: bool) -> Result<serde_json::Value, EngineError>;
    async fn resolve_locator_node(&self, chain: &LocatorChain) -> Result<Vec<ResolvedDomNode>, EngineError>;

    // Trusted native input primitives
    async fn mouse_move(&self, x: f64, y: f64) -> Result<(), EngineError>;
    async fn mouse_click(&self, x: f64, y: f64, button: MouseButton, click_count: u8) -> Result<(), EngineError>;
    async fn key_press(&self, key_chord: &str) -> Result<(), EngineError>;
    async fn insert_text(&self, text: &str) -> Result<(), EngineError>;
    async fn set_input_files(&self, target: &NodeTarget, paths: Vec<PathBuf>) -> Result<(), EngineError>;

    // Raw RGBA framebuffer capture (decoded or shared-memory mapped)
    async fn capture_rgba(&self, opts: CaptureOptions) -> Result<RawRgbaFrame, EngineError>;

    // Event subscription (console, pageerror, network lifecycle, DOM settle pings, dialogs)
    fn subscribe_events(&self) -> broadcast::Receiver<EngineRawEvent>;
    async fn close(&self) -> Result<(), EngineError>;
}
```

`EngineCapabilities` explicitly flags minor engine differences (e.g., `supports_cdp_backend_node_id: bool`, `supports_network_interception: bool`, `supports_freeze_lifecycle: bool`) so `playrightd` chooses the optimal path automatically.

---

## 3. `playright-webkit` Native Helper (`swift/playright-webkit`)

### 3.1 Process & Window Architecture

Compiled as a tiny standalone macOS binary (`< 2 MB` executable) using **Swift 6** + AppKit + WebKit + Metal:

- **Zero Dock / Zero Focus Hijack**:
  - Initializes `NSApplication.shared` with `setActivationPolicy(.prohibited)`. Never appears in the Dock, Command+Tab switcher, or menu bar, and never steals keyboard focus from the user's editor or terminal!
- **Offscreen Buffered Host Window**:
  - Why an offscreen `NSWindow` instead of an unattached `WKWebView`? Unattached `WKWebView` instances do not trigger real layout passes, `requestAnimationFrame` ticks, `IntersectionObserver`, or GPU compositing properly.
  - Solution: each `WebKitPage` attaches to an offscreen borderless `NSWindow` (`styleMask: .borderless`, `backing: .buffered`, `alphaValue: 0.0`, `ignoresMouseEvents: true`, positioned at `(-10000, -10000)` with explicit `NSBackingStoreBuffered` sized to exact viewport dimensions). When `deviceScaleFactor` is `2.0`, uses a Retina-backed offscreen layer context so screenshots match MacBook Pro crispness.
- **Process Lifecycle**:
  - Spawned lazily on first `--engine webkit` or `--engine both` command.
  - Managed via `playrightd` parent death watchdog (`kqueue` `EVFILT_PROC` `NOTE_EXIT` on parent PID so `playright-webkit` never orphans if `playrightd` receives `SIGKILL`).

### 3.2 Per-Session State Isolation & Auth Hydration

- Each `EngineContext` creates an isolated `WKWebViewConfiguration`:
  - `configuration.websiteDataStore = WKWebsiteDataStore.nonPersistent()` (zero leakage into Safari's user profile or between PlayRight sessions!).
  - `configuration.preferences.isElementFullscreenEnabled = false` and `javaScriptCanOpenWindowsAutomatically = true` (routed cleanly or trapped).
  - **Cookies**: `websiteDataStore.httpCookieStore.setCookie(...)` and `getAllCookies(...)` map 1:1 with `CookieRecord`.
  - **Pre-Document Init Scripts**: `WKUserContentController.addUserScript(WKUserScript(..., injectionTime: .atDocumentStart, forMainFrameOnly: false))` injects:
    1. `localStorage` & `sessionStorage` hydration for `HibernatedTabState` and `--as <profile>`.
    2. PlayRight's telemetry & settle runtime bridge.
- **Lean Content Blocking via `WKContentRuleList`**:
  - Optional `--lean` / `block_media_when_lean` compiles native WebKit JSON content-blocking rules via `WKContentRuleListStore` (executed directly in WebKit's C++ network process with near-zero CPU overhead) to block tracking scripts, analytics, or video streams.

### 3.3 High-Speed Rust $\leftrightarrow$ Swift IPC & POSIX Shared Memory Frame Ring

Sending 1280×800×4 (~4 MB) RGBA screenshots through Base64 or JSON pipes hurts latency. Instead:

```text
  playrightd (Rust) <====== Unix Domain Socket (MsgPack RPC) ======> playright-webkit (Swift)
         ^                                                                     |
         |                      POSIX Shared Memory                            |
         +---- mmap("/pr_wk_<pid>_slot_<0..3>") <---- Metal/CGImage RGBA ------+
```

1. On startup, `playright-webkit` allocates 4 POSIX shared memory slots (`shm_open` + `ftruncate` + `mmap`, 16 MB each, cleaned up on exit) supporting up to 4K Retina buffers.
2. When `capture_rgba` runs:
   - Swift calls `WKWebView.takeSnapshot(with: config)` $\rightarrow$ receives `NSImage` / `CGImage` directly from WebKit's Metal/CoreAnimation compositor.
   - Copies/converts pixel rows via `CGContext` straight into shared memory slot `k` (`BGRA8` or `RGBA8`), **never touching PNG/Base64 encoding in Swift**.
   - Sends compact 32-byte MessagePack reply `{ slot: k, width, height, stride, seq }` over the socket.
3. Rust `crates/playright-vision` reads directly from the `mmap`'d slice, renders SoM badges or runs YIQ visual diff, and encodes WebP—all in **< 15 ms total**.

---

## 4. Solving WebKit Automation Without Public CDP

Because Apple restricts WebKit's private Remote Inspector protocol on production macOS builds without special entitlements, `playright-webkit` implements rock-solid automation natively using public AppKit + WebKit APIs:

### 4.1 Trusted Input Event Synthesis (`isTrusted === true`)

Simply calling `.click()` in JavaScript fails on modern frameworks (Radix UI, React Aria, Stripe Elements, `<input type="file">`, `:hover` menus, `PointerEvent` state machines) because `Event.isTrusted` is `false`.

`playright-webkit` synthesizes real macOS `NSEvent` objects delivered straight to the `WKWebView` responder chain (`NSApp.sendEvent` / `wkWebView.mouseDown(with:)` / `wkWebView.keyDown(with:)`):
- **Mouse Events**:
  - Translates CSS viewport `(x, y)` to AppKit flipped NSWindow coordinates `(x, viewHeight - y)`.
  - Dispatches sequenced `mouseMoved` $\rightarrow$ `leftMouseDown` (`clickCount = 1` or `2`) $\rightarrow$ `leftMouseUp` directly onto `wkWebView` (never warping the user's physical mouse cursor!).
  - Verified behavior: fires authentic WebKit `PointerEvent`, `MouseEvent` (`isTrusted: true`), CSS `:hover`/`:active` pseudo-classes, and focus transitions.
- **Keyboard Events**:
  - Maps PlayRight key chords (`Enter`, `Escape`, `Backspace`, `Tab`, `ArrowDown`, `Meta+k`, `Shift+Tab`) to macOS virtual keycodes (`kVK_*`) and `NSEvent.ModifierFlags`, dispatching `keyDown` + `keyUp` + `interpretKeyEvents` for native text editing.
  - `insert_text` uses `wkWebView.insertText(_:replacementRange:)` / `NSTextInputClient` directly so React 19 / Vue controlled inputs receive authentic native input composition and `InputEvent`s.

### 4.2 Programmatic File Uploads & Dialogs (`WKUIDelegate`)

- **File Inputs (`set_input_files`)**:
  1. Rust records pending file URLs `[URL]` on the target `WebKitPage`.
  2. Swift triggers a trusted click on the `<input type="file">` element.
  3. WebKit invokes `WKUIDelegate.webView(_:runOpenPanelWith:initiatedByFrame:completionHandler:)`.
  4. Instead of opening a Finder sheet, `playright-webkit` immediately calls `completionHandler(pendingFileURLs)` cleanly and zero-click!
- **JS Dialogs (`alert` / `confirm` / `prompt`)**:
  - Intercepted via `WKUIDelegate` (`runJavaScriptAlertPanelWithMessage`, `Confirm`, `TextInput`). Never blocks the thread on modal OS windows; emits `EngineRawEvent::Dialog` and auto-accepts/dismisses according to session handler (default: record message in telemetry & dismiss, matching Playwright).

### 4.3 Telemetry, HTTP Status & Smart Settle Bridge

- **Main & Sub-frame Navigation Status**: `WKNavigationDelegate.webView(_:decidePolicyFor navigationResponse:)` reads `(navigationResponse.response as? HTTPURLResponse)?.statusCode` and headers directly from WebKit's native network delegate.
- **JS Runtime Telemetry & `fetch`/`XHR` Settle Hook**:
  - Injected at `.atDocumentStart` in page world for network/console hooks, plus an **isolated `WKContentWorld`** (`WKContentWorld.world(name: "playright")`) for DOM walking, actionability checks, `MutationObserver` assertions, and selector evaluation—preventing page scripts from monkey-patching or seeing PlayRight's internal DOM helpers!
  - Communicates back to Swift via `WKScriptMessageHandlerWithReply` (`window.webkit.messageHandlers.playright.postMessage(...)`), capturing `console.error`, `uncaught error`, `unhandledrejection`, `fetch`/`XHR` non-2xx bodies (first 512 bytes), and in-flight request counts (applying the exact same `ignore_url_patterns` HMR filter).

---

## 5. Dual-Engine Workflows (`--engine chromium | webkit | both`)

### 5.1 Interactive Agent Cross-Browser Check (`playright diff-engines`)

An agent fixing CSS layout or Safari-specific bugs can validate **both** engines in one command:

```bash
playright open http://localhost:3000/pricing --as pro --engine both
playright diff-engines --session my-task
```

Execution inside `playrightd`:
1. Hydrates the exact same URL, viewport, auth profile (`pro`), and scroll state in both a Chromium context and a `playright-webkit` context concurrently.
2. Waits for Smart Settle in both engines.
3. Captures `chromium.webp`, `webkit.webp`, and computes a **Perceptual Cross-Engine Visual Diff** (`engine-diff.webp`) + layout bounding-box drift report for key landmark/button elements (filtering minor subpixel font rendering noise via configurable `--threshold`, default `0.15`).
4. Returns a dual Context Capsule comparing any console errors, HTTP failures, or visual divergence percentages (`"Visual divergence: 0.42% (within threshold)"` vs `"Visual divergence: 8.7% — layout shift detected on @4 [button] 'Subscribe'"`).

### 5.2 Multi-Engine `@playright/test` Matrix

In `playright.config.ts`:
```ts
import { defineConfig } from '@playright/test';

export default defineConfig({
  projects: [
    { name: 'chromium', use: { engine: 'chromium' } },
    { name: 'webkit',   use: { engine: 'webkit' } },
  ],
});
```
Running `playright test` executes the entire suite across both Chromium and macOS native WebKit inside the same `playrightd` memory budget—giving Safari + Chrome E2E verification with **zero extra browser binaries installed**.

### 5.3 Linux / CI Fallback Behavior

On non-macOS hosts (e.g., GitHub Actions Ubuntu runners):
- `EngineKind::WebKit` checks if `playright-webkit` is available; if running on Linux, reports a clear `UnsupportedByEngine` unless configured with `fallback_to_chromium_on_ci = true` (optional explicit project flag) or running on macOS runners (`macos-latest`).

---

## 6. Phase 3 Acceptance Criteria & Benchmarks

1. **Zero-Download Footprint**: `playright-webkit` binary size **< 5 MB**, requiring **0 MB** external browser downloads on macOS.
2. **Apple Silicon Memory Budget**: 1 active `playright-webkit` helper hosting 4 live `WKWebView` contexts stays under **< 380 MB total added RSS** (and < 15 MB helper overhead when idle).
3. **`isTrusted` Real-World Compatibility Suite**: Passes interactive test matrix against:
   - Radix UI / shadcn DropdownMenu, Dialog, and Tooltip (`:hover` + `PointerEvent` dismissal)
   - React 19 controlled `<input>` & `<textarea>`
   - `<input type="file">` upload via `WKUIDelegate` without Finder dialog popup
   - CSS `backdrop-filter`, `position: sticky`, and WebGL/Canvas snapshot capture via `takeSnapshot`.
4. **Shared Memory Snapshot Speed**: `WKWebView.takeSnapshot` $\rightarrow$ POSIX `shm` $\rightarrow$ Rust SoM + WebP encode completes in **< 35 ms** at 1280×800 (`deviceScaleFactor: 2.0`).
5. **Cross-Engine Matrix Parity**: Running a 20-test `@playright/test` suite with `projects: ['chromium', 'webkit']` passes 100% cleanly on both engines via the exact same `Locator` and `expect` semantics.
