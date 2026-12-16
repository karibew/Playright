# PlayRight Master System Architecture

This document defines the cross-cutting architectural contracts shared across **Phase 1** ([Core Daemon & Agent CLI](docs/specs/phase-1-core-daemon-and-agent-cli.md)), **Phase 2** ([`@crewkit/playright` Runner & Recorder](docs/specs/phase-2-e2e-test-runner-and-recorder.md)), and **Phase 3** ([macOS Native `WKWebView` Dual-Engine](docs/specs/phase-3-webkit-native-dual-engine.md)).

---

## 1. Design Tenets & Performance Budgets

1. **Single Shared Control Plane (`playrightd`)**: Only one daemon process exists per OS user. All interactive agent commands, MCP calls, and `@crewkit/playright` workers route over a local Unix Domain Socket (`~/.playright/playrightd.sock`).
2. **Engine-Agnostic Core**: Tab hibernation, Set-of-Mark (SoM) vision composition, pixel diffing, telemetry deltas, auth profile cloning, action batching, and E2E test recording live inside `playrightd`—never duplicated per browser backend.
3. **Bounded Memory Under Heavy Agent Concurrency**: A single browser engine hosts isolated contexts up to a configurable active tab ceiling (`max_hot_tabs`). Idle sessions automatically freeze and dehydrate to disk (`~50 KB` metadata footprint) rather than holding 200–400 MB renderers in RAM.
4. **Zero-Base64 Binary Transfers When Desired, Frictionless JSON for TS**: Clients negotiate framing on socket connect with a 1-byte protocol prefix (`'M'` for MessagePack, `'J'` for UTF-8 JSON). Screenshots are written directly to `~/.playright/cache/frames/` or transferred as raw bytes over MessagePack/shared memory.

### System Target Budgets (Apple Silicon M-series Baseline)

| Metric | Target Budget | Measurement Basis |
| :--- | :--- | :--- |
| `playrightd` base RSS (daemon only, no tabs) | **< 25 MB** | `tokio` single binary RSS |
| 1 shared Chromium instance + 1 pre-warmed context | **~160–220 MB** | Total Chromium process tree |
| 15 parallel agent sessions (`max_hot_tabs = 4`) | **< 650 MB total** | Daemon + Chromium + 4 live + 11 cold |
| `playright open <url>` (warm standby context) | **< 25 ms** daemon overhead | Dispatch to navigation start |
| Cold-rehydration (`COLD` $\rightarrow$ `HOT`) | **80–150 ms** + page load | Context alloc + restore + nav |
| `playright snap` (capture + SoM + WebP encode) | **< 45 ms** at 1280×800 | Engine frame $\rightarrow$ file ready |
| `@crewkit/playright` runner startup overhead | **< 50 ms** | CLI spawn $\rightarrow$ first test step |

### Process lifetime (#92)

Nothing PlayRight starts outlives its owner, even an owner killed with SIGKILL. `playright test` and `playrightd` each start one reaper: a hidden `playright __reaper` process (`crates/playright-daemon/src/reaper.rs`). It is double-forked into its own session, so it is outside the owner's process tree (init or the nearest subreaper adopts it), and it ignores SIGINT, SIGTERM, SIGHUP and SIGQUIT.

The owner holds the write end of the reaper's stdin. It registers what it starts on that pipe, and unregisters what it cleans up itself. When the pipe closes, which happens however the owner dies, the reaper kills what is still registered and exits:
- **The runner:**
  - test workers, registered by pid;
  - the `globalSetup` group. The reaper waits up to 120 s for the setup process to run its teardown, then kills the group.
- **The daemon** registers dedicated `webServer` process groups and, when started by the CLI in a separate session, its own group containing Chromium and the WebKit helper.

A normal run unregisters everything it cleans up. A reaper killed while its owner is alive is not replaced.

### Resource monitoring (#95)

The owner-only `top.sock` accepts a big-endian u32. Zero requests one MessagePack snapshot. A positive runner PID registers a connection whose phase updates track setup, waiting, running and teardown until EOF. Registration and updates run in the background with a 100 ms timeout per operation. A watch channel coalesces changes to the phase, slot count and active worker PIDs. Child pages inherit their root session's worker PID. Reading a snapshot leaves the idle timer and tab lifecycle untouched. Fast session metadata includes the time of the last lifecycle transition and the requesting worker PID for leased test contexts.

The CLI samples the OS process table once per refresh and keeps descendants of registered roots. Each reaper launcher reports its detached child's PID over a private pipe. This makes the reaper a separate sampling root with the same owner. The closest root wins. Chromium renderer roles come from the browser-level `SystemInfo.getProcessInfo` command with a bounded timeout and an executable-name fallback. Per-kind totals partition the process rows. Run and session views reference the same samples and must not be added to these totals.

### Worker budget (#94)

The daemon shares a FIFO semaphore across runner projects. Each project opens a same-UID connection to `workers.sock`, requests its desired concurrency as a big-endian u32, and receives a positive grant capped by `daemon.max_workers`. A zero before the grant signals that the request is queued. EOF cancels a pending request or returns the grant. The runner holds the connection across all chunks, repeats and replacement workers for the project. Global hooks and test discovery run outside the worker pool.

### Web server leases (#96)

Each runner holds a private Unix connection to `servers.sock` per server through global teardown. Both peers check the effective UID. A single MessagePack request carries the canonical working directory, command, runner environment with server overrides, readiness URL and policy. The daemon starts the shell with that environment and returns the allocated address after readiness. Browser RPC and MCP expose no server launch command. EOF releases the lease even after runner SIGKILL.

A daemon-wide pool serializes admission and process creation. Concurrent runs with the same directory, command, environment and origin share one process group, including during startup. Each run probes its own path with its own timeout outside the pool lock. Fixed ports are released on the last disconnect. Port-zero servers receive an allocated `PORT` and may remain warm until idle expiry or capacity pressure. The pool evicts the oldest idle server first. When all slots are actively leased, the request waits in a FIFO queue: the daemon sends a `Queued` frame (the runner prints that it is waiting), then the final `Ready` or `Failed` frame. EOF removes a queued request, so a killed runner leaves the queue, and the runner bounds the wait with `--global-timeout`. Time spent queued does not count against the server's `timeout`. A run takes all its server leases before any worker slots and holds them to the end, so a run waiting for workers never waits for a server; runs with several servers lease them under `web-server-gate.lock` so two of them cannot each hold part of the pool. That lock is polled, so those runs wait outside the FIFO order. A run that already holds as many servers as `max_web_servers` gets an error instead of waiting for itself. The server inherits the umask the daemon had before it tightened its own to 0o077 (the user's), and its working directory is the config directory, as in Playwright. A lease belongs to one generation, so late disconnects cannot release a replacement server.

The reaper handles daemon death immediately. As a fallback on Linux and macOS, the daemon also records each group's leader PID and kernel start time in the private runtime directory. The next daemon holds the instance lock and checks both values and group leadership before killing a surviving group. It skips unverifiable identities. No command or environment is written to disk.

---

## 2. System Topology & Component Boundaries

```text
+-----------------------------------------------------------------------------+
|                              CLIENT LAYER                                   |
|  1. `playright` CLI (`crates/playright-cli`)     -> MsgPack over UDS        |
|  2. `playright mcp` stdio bridge (in same bin)   -> MsgPack over UDS        |
|  3. `@crewkit/playright` workers (`packages/test`) -> JSON over UDS         |
+--------------------------------------+--------------------------------------+
                                       | ~/.playright/playrightd.sock (0600)
                                       v
+-----------------------------------------------------------------------------+
|                          DAEMON LAYER (`playrightd`)                        |
|  crates/playright-daemon                                                    |
|  +------------------------+  +---------------------+  +------------------+  |
|  | Session & Isolation    |  | Hot/Cold Tab Pool   |  | Telemetry Buffer |  |
|  | Resolver & Lease Mgr   |  | Freeze & Rehydrator |  | & Error Extractor|  |
|  +------------------------+  +---------------------+  +------------------+  |
|  +------------------------+  +---------------------+  +------------------+  |
|  | Smart Settle &         |  | Action Batcher &    |  | Auth Profile     |  |
|  | Actionability Engine   |  | E2E Action Recorder |  | Vault Manager    |  +
|  +------------------------+  +---------------------+  +------------------+  |
|  +-----------------------------------------------------------------------+  |
|  | Vision Subsystem (`crates/playright-vision`)                          |  |
|  | SoM Badge Compositor | WebP Encoder | YIQ Perceptual Diff Engine      |  |
|  +-----------------------------------------------------------------------+  |
+--------------------------------------+--------------------------------------+
                                       | `BrowserEngine` Trait (`crates/playright-engine`)
              +------------------------+------------------------+
              |                                                 |
              v                                                 v
+------------------------------------+      +------------------------------------+
| ChromiumCdpEngine                  |      | WebKit engine (Phase 3)            |
| (`crates/playright-cdp`)           |      | (`crates/playright-webkit` +       |
| - `--remote-debugging-pipe` FD 3/4 |      |  `swift/playright-webkit` helper)  |
| - Multi `BrowserContext` isolation |      | - Headless `NSApplication` helper  |
| - Pre-warmed standby context pool  |      | - `WKWebsiteDataStore.nonPersistent|
|                                    |      | - JSON over UDS + POSIX shm frames |
+------------------------------------+      +------------------------------------+
```

### Crate & Package Responsibilities

| Component | Language | Responsibility |
| :--- | :--- | :--- |
| `crates/playright-protocol` | Rust | Wire framing, `RpcRequest`, `RpcResponse`, `Command`, `ErrorCode`, `ContextCapsule`, `TelemetryDelta`, `BatchStep` (`batch.rs`), `LocatorChain` and locator/assertion kinds (`locator.rs`). Zero I/O dependencies. |
| `crates/playright-engine` | Rust | Async `BrowserEngine`, `EngineContext`, `EnginePage` traits and canonical engine-independent types (`CookieRecord`, `OriginStorageSnapshot`, `HibernatedTabState`, `CapturedFrame`, `EngineRawEvent`), plus the injected DOM/locator scripts (`dom_js.rs`, `locator_js.rs`). |
| `crates/playright-cdp` | Rust | Custom minimal CDP client communicating over OS pipes (`\0`-delimited JSON), Chromium binary discovery, memory-hardened flags, process supervisor. |
| `crates/playright-vision` | Rust | Pure-Rust RGBA frame processing and WebP encoding (`image`), greedy overlap-avoiding SoM badge drawing, YIQ perceptual diff + anti-aliasing filter. |
| `crates/playright-daemon` | Rust | `playrightd` runtime: socket server, session resolver, LRU hibernation state machine, HMR-aware smart settle, server-side locator/assertion loop, telemetry ring buffers, recorder. |
| `crates/playright-cli` | Rust | User/agent entry point (`playright`), daemon auto-launcher (`flock`), human/JSON/capsule output formatters, `playright mcp` stdio server, TS test coordinator launcher. |
| `crates/playright-webkit` | Rust | macOS-only `BrowserEngine` for WebKit: spawns and supervises the Swift helper, talks JSON to it over a Unix socket, reads captured frames from its POSIX shared-memory ring (`/prwk_<pid>…`). Builds the helper from `build.rs`. |
| `packages/test` | TypeScript | `@crewkit/playright` drop-in Playwright API (`test`, `expect`, `Page`, `Locator`, `defineConfig`), lightweight TS worker pool speaking length-prefixed JSON to `playrightd`. |
| `swift/playright-webkit` | Swift 6 | macOS-only headless `WKWebView` helper binary: JSON commands over a Unix socket, frames captured with `WKWebView.takeSnapshot` and handed over through POSIX shared memory (`shm_open`). |

---

## 3. Local IPC Wire Protocol (`crates/playright-protocol`)

### 3.1 Transport & Handshake

- **Socket path**: `$PLAYRIGHT_RUNTIME_DIR/playrightd.sock` (default `~/.playright/playrightd.sock`), created with `umask 0077` (owner-only `0600` permissions).
- **Negotiation byte**: Immediately upon opening a connection, the client sends **1 ASCII byte** identifying serialization mode for the lifetime of that TCP/UDS stream:
  - `0x4D` (`'M'`): **MessagePack** (`rmp-serde` named/compact map encoding; zero base64 overhead for `Vec<u8>` raw screenshots).
  - `0x4A` (`'J'`): **UTF-8 JSON** (used by `@crewkit/playright` TypeScript workers to avoid native Node/Bun bindings; binary payloads if ever transmitted inline use file paths or base64).
- **Message Framing**: Every message in both directions uses:
  ```text
  +--------------------+------------------------------------------+
  | length: u32 (LE)   | payload: [u8; length] (MsgPack or JSON)  |
  +--------------------+------------------------------------------+
  ```
  Maximum frame size: **64 MiB** (`MAX_FRAME_BYTES = 67_108_864`). Frames exceeding this trigger `ProtocolError` and immediate stream close.

### 3.2 Canonical Envelopes

```rust
pub const PROTOCOL_VERSION: u16 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcRequest {
    pub protocol_version: u16,
    pub request_id: u64,
    pub session_id: String,
    #[serde(default)]
    pub client_pid: Option<u32>,
    pub command: Command,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcResponse {
    pub protocol_version: u16,
    pub request_id: u64,
    pub session_id: String,
    pub status: ResponseStatus, // Ok | Error
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<ResponsePayload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub telemetry_delta: Option<TelemetryDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry_total_recorded: Option<usize>, // Set by `console` / `network`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_url: Option<PageUrlStamp>,          // Main-frame URL + navigation seq, keeps `page.url()` current
}
```

There is no server-push event stream: console, network and page errors reach the client as the `telemetry_delta` of its next response.

### 3.3 Machine-Readable `ErrorCode` Enum

Every failure maps to a deterministic `ErrorCode` so both AI agents and `@crewkit/playright` reporters can act programmatically without regex-parsing freeform strings:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    InvalidRequest,
    ProtocolVersionMismatch,
    SessionNotFound,
    SessionBusy,
    EngineUnavailable,
    EngineDisconnected,
    NavigationFailed,
    NavigationTimeout,
    SettleTimeout,
    ElementNotFound,
    ElementNotVisible,
    ElementDisabled,
    ElementObscured,
    ElementNotStable,
    StaleRef,
    StrictModeViolation,   // Locator matched > 1 element when 1 required
    AssertionFailed,
    VisualDiffFailed,
    ProfileNotFound,
    HibernationRestoreFailed,
    ScriptEvaluationError,
    BatchStepFailed,
    UnsupportedByEngine,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_step_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub near_matches: Option<Vec<ElementRefSummary>>, // Top 3 fuzzy matches for agent self-healing
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_path: Option<String>,               // Failure state screenshot if captured
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,                    // Assertion failures
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual: Option<String>,
    pub retryable: bool,
}
```

---

## 4. Session Identity & Multi-Agent Isolation Model

Multiple agents running concurrently in separate shells, subagent processes, or IDE terminals must never share cookies, DOM state, or `@ref` tables unless explicitly requested.

### 4.1 Deterministic Session Resolution Precedence

When `playright` CLI executes any session-scoped command, `session_id` is resolved in strict priority order:

1. **Explicit flag**: `--session <id>`
2. **PlayRight environment variable**: `PLAYRIGHT_SESSION=<id>`
3. **Orchestrator / Agent ID**: `AGENT_SESSION_ID` or `CLAUDE_SESSION_ID` or `CODEX_THREAD_ID` (if set and non-empty)
4. **TTY + Terminal Session Signature**: SHA-256 prefix (`12 hex chars`, e.g. `tty-a4f9c201e83b`) of `tty_device_path:session_id` (`getsid(0)`, falling back to the parent PID) when stdin or stdout is a terminal (`crates/playright-cli/src/session_id.rs`).
5. **Fallback**: `"default"` (when invoked detached with no TTY and no env/flag).

Session IDs must match `^[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}$`.

### 4.2 Strict Isolation Guarantees Per Session

Each logical session maps to a `SessionEntry` (`crates/playright-daemon/src/session.rs`) owning:

- **Isolated Engine Context**:
  - Chromium: dedicated incognito `BrowserContext` (`Target.createBrowserContext({ disposeOnDetach: true })`).
  - WebKit: dedicated `WKWebViewConfiguration` backed by `WKWebsiteDataStore.nonPersistent()`.
- **Separate State Partitions**: Cookies, `localStorage`, `sessionStorage`, IndexedDB, CacheStorage, ServiceWorkers, HTTP auth cache, geolocation/permissions, and `extraHTTPHeaders` cannot bleed across sessions.
- **Independent Navigation & Ref Table**: Each session maintains its own active tab(s), ref table (`ref_map`, `@1..@N`, plus `prev_ref_map` for stale-ref diagnostics), action recorder buffer (`action_log`), and telemetry delivery cursor (`last_delivered_seq`).
- **Per-Session Lock**: each `SessionEntry` sits behind its own async mutex, which serializes mutating commands (`click`, `fill`, `open`, `do`) while allowing concurrent read-only telemetry inspection (`status`, `console`, `network`).

---

## 5. Memory Architecture & Hot/Cold Tab Hibernation State Machine

To keep 15+ concurrent agent sessions under **650 MB** while preserving pixel-accurate visual rendering, `playrightd` manages every tab through a 4-state lifecycle governed by an LRU eviction scheduler and the macOS kernel memory pressure level.

### 5.1 Tab Lifecycle State Machine

```text
                  claim_prewarmed()
  [PREWARMED] -------------------------> [HOT]
  (blank context,                        (live renderer,
   ~12 MB idle)                           active DOM/GPU)
                                           |         ^
               idle > freeze_after_secs    |         | any command
               (default: 30s)              v         | (Page.setWebLifecycleState: active,
                                        [FROZEN]     |  ~5ms wakeup)
                                        (timers/RAF  |
                                         throttled,  |
                                         ~0% CPU)    |
                                           |         |
               LRU overflow OR             |         |
               idle > hibernate_after_secs |         |
               OR macOS MemoryPressure     v         | rehydrate() (~80-150ms)
                                        [COLD] ------+
                                        (renderer killed,
                                         state in ~/.playright/hibernated/<id>.msgpack,
                                         ~50 KB in RAM)
```

### 5.2 Exact Transitions & Invariants

| State | Engine Representation | CPU | Typical RAM / Tab | Transition Triggers |
| :--- | :--- | :--- | :--- | :--- |
| `PREWARMED` | Empty `BrowserContext` + `about:blank` target | 0% | ~12–18 MB | Created proactively by background pool (`prewarmed_contexts = 1`). |
| `HOT` | Active page receiving commands | Active | 80–250 MB | Claimed from `PREWARMED`, navigated, or awakened from `FROZEN`/`COLD`. |
| `FROZEN` | Live renderer suspended (`Page.setWebLifecycleState("frozen")` in CDP; throttled/suspended in WebKit) | ~0% | 80–250 MB | Session idle `> freeze_after_secs` (default `30s`) and not pinned. |
| `COLD` | Context disposed; serialized `HibernatedTabState` on disk + cached `last_raw.webp` / `last_som.webp` | 0% | ~50 KB metadata | 1. `(HOT + FROZEN) > max_hot_tabs` triggers LRU eviction of oldest non-pinned `FROZEN` (or `HOT`) tab.<br>2. Session idle `> hibernate_after_secs` (default `600s`).<br>3. macOS memory pressure, read from the `kern.memorystatus_vm_pressure_level` sysctl (`WARN` shrinks cap to `max(2, cap/2)`, `CRITICAL` forces cap to `1`). |

### 5.3 Dehydration Snapshot Schema (`HibernatedTabState`)

Before disposing a tab's `BrowserContext`, `playrightd` captures an atomic snapshot stored at `~/.playright/hibernated/<session_id>.msgpack`:

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HibernatedTabState {
    pub schema_version: u16,
    pub session_id: String,
    pub tab_id: String,
    pub engine: EngineKind,
    pub url: String,
    pub title: String,
    pub viewport: ViewportConfig,                         // Includes device_scale_factor
    pub auth_profile: Option<String>,
    pub cookies: Vec<CookieRecord>,                       // Includes HttpOnly & Secure via Engine API
    pub origin_storage: Vec<OriginStorageSnapshot>,       // Per-origin localStorage + sessionStorage maps
    pub scroll_state: ScrollSnapshot,                     // Window (x, y) + scrollable container selectors
    pub form_drafts: Vec<FormFieldDraft>,                 // Selector + value/checked for dirty inputs
    pub extra_headers: BTreeMap<String, String>,
    pub last_raw_screenshot_path: Option<String>,
    pub last_som_screenshot_path: Option<String>,
    pub dirty_live_state_warning: bool,                   // True if active WebSocket/WebRTC/unsaved file input existed
    pub hibernated_at_unix_ms: u64,
    pub refs: Vec<HibernatedRef>,                         // `@N` table (role, name, css) so refs keep their meaning across a daemon restart
}
```

### 5.4 Transparent Rehydration Sequence

When an agent sends a command targeting a `COLD` tab:
1. If command is read-only `snap --cached` or `status`, serve directly from `HibernatedTabState` + `last_som_screenshot_path` in **< 2 ms** without waking the renderer.
2. Otherwise:
   - Claim a `PREWARMED` context (triggering async replenishment + LRU eviction of another idle tab if at cap).
   - Inject `cookies` via engine cookie store API (`Storage.setCookies` / `HTTPCookieStore`).
   - Register a pre-document bootstrap script (`Page.addScriptToEvaluateOnNewDocument` / `WKUserScript`) that populates `localStorage` & `sessionStorage` immediately when the matching origin loads before app JS reads `window.localStorage`.
   - Navigate to `state.url`, wait for Smart Settle, restore scroll offsets and dirty `form_drafts` (matched by `[id]`/`[name]`/CSS path), recompute the ref table, and execute the pending command.
   - Annotate the returned `ContextCapsule` with `rehydrated: true` (and `dirty_live_state_warning` if an in-memory WebSocket/WebRTC stream existed prior to eviction).

### 5.5 Pinning & Test Lease Guards

- **Explicit Pinning (`playright sessions pin` / `playright sessions unpin`)**: Pinned sessions cannot be evicted to `COLD` unless `CRITICAL` kernel memory pressure occurs.
- **Test Lease Protection (`@crewkit/playright`)**: Active test contexts leased by `playright test` workers (`LeaseTestContext` / `ReleaseTestContext`) are automatically pinned for the duration of the test; test parallelism is bounded by the runner's `--workers`.
- **Hibernation Opt-Out**: `PLAYRIGHT_NO_HIBERNATE=1` or `hibernate_after_secs = 0` disables cold eviction for debugging.

---

## 6. Monorepo Structure & User Configuration

### 6.1 Runtime Directory Layout (`~/.playright/`)

```text
~/.playright/
├── config.toml                 # User/team defaults (optional)
├── playrightd.sock             # Unix Domain Socket (0600)
├── playrightd.pid              # Daemon PID
├── playrightd.lock             # `flock` startup mutex
├── daemon-instance.lock        # Held by the running daemon; a second daemon exits
├── workers.sock                # Worker budget (#94), 0600
├── servers.sock                # webServer leases (#96), 0600
├── top.sock                    # Live resource monitor (#95), 0600
├── web-server-gate.lock        # `flock` taken by runs that lease several webServers
├── web-servers/                # Private identity records (leader PID, start time) of live servers, for reaping after a daemon crash
├── playrightd.log              # Append-only while running, truncated at the configured limit
├── retention-v1/               # Private ownership records for garbage collection
├── playright-downloads/        # Private per-process downloads, separated by engine and context
├── browsers/                   # Managed chrome-headless-shell-<version>/ builds (pinned per release, its archive SHA-256 pinned per platform and recorded in `.verified-sha256`; `--latest` builds are HTTPS-only; `.active` names the one the launcher runs). The first daemon start installs the pinned build here if no headless shell is found; daemons isolated with PLAYRIGHT_RUNTIME_DIR look here after their own browsers/
├── profiles/                   # Saved auth profiles (`<name>.json`, 0600)
├── chrome-profile/             # Private user-data directories for the shared browser
├── hibernated/                 # Serialized COLD tab state (`<session>.msgpack`)
└── cache/
    └── frames/                 # WebP raw & SoM-annotated screenshots (auto-pruned LRU)
```

### 6.2 Configuration Schema (`~/.playright/config.toml`)

```toml
[daemon]
idle_timeout_secs = 1800          # Daemon shuts down after 30 min with zero active/cold sessions
max_sessions = 64
max_workers = 4                   # Shared test-worker budget (default: min(cores/2, RAM/4 GiB), 1-8)
max_web_servers = 2               # Managed webServer processes at once; further runs wait in a queue
web_server_idle_secs = 30         # Dynamically allocated servers stay warm this long after the last run
frame_cache_max_mb = 256          # Auto-prune oldest cached screenshots above 256 MB

[memory]
max_hot_tabs = 4                  # Max simultaneous HOT + FROZEN tabs in engine RAM
prewarmed_contexts = 1            # Spare blank contexts ready for instant `open`
freeze_after_secs = 30            # Freeze timers/RAF after 30s idle
hibernate_after_secs = 600        # Evict FROZEN tab to COLD after 600s idle
respect_macos_memory_pressure = true

[engines.chromium]
binary_path = "auto"              # "auto" | explicit path to Chrome / chrome-headless-shell
headless = true
renderer_process_limit = 6
js_max_old_space_mb = 256
gpu_mem_available_mb = 256
gpu = false                       # Headless renders in software (saves the ~250 MB GPU process); headed always uses the GPU
default_viewport = { width = 1280, height = 800, device_scale_factor = 1.0 }

[settle]
quiet_window_ms = 50
default_timeout_ms = 5000
ignore_url_patterns = [
  "*/_next/webpack-hmr*",
  "*/__nextjs_original-stack-frame*",
  "*/@vite/client*",
  "*/__vite_ping*",
  "*/sockjs-node*",
  "*://*.posthog.com/*",
  "*://*.sentry.io/*",
  "*://www.google-analytics.com/*"
]

[vision]
max_som_badges = 120

[retention]
results    = { max_age_days = 14, max_mb = 512 }
frames     = { max_age_days = 7,  max_mb = 256 }
hibernated = { max_age_days = 30, max_mb = 128 }
profiles   = { max_age_days = 1,  max_mb = 256 }
downloads  = { max_age_days = 1,  max_mb = 256 }
temp       = { max_age_days = 1,  max_mb = 64 }
logs       = { max_age_days = 7,  max_mb = 16 }
```

These are every key `PlayRightConfig` reads (`crates/playright-daemon/src/config.rs`); the WebKit engine has no config section. Environment overrides: `PLAYRIGHT_RUNTIME_DIR`, `PLAYRIGHT_MAX_WORKERS`, `PLAYRIGHT_MAX_HOT_TABS`, `PLAYRIGHT_FREEZE_SECS`, `PLAYRIGHT_HIBERNATE_SECS`, `PLAYRIGHT_DAEMON_IDLE_SECS`, `PLAYRIGHT_NO_HIBERNATE=1`, `PLAYRIGHT_HEADED=1`, `PLAYRIGHT_CHROME_GPU=1`.

### 6.3 Disk retention

Run `playright gc --dry-run` to preview cleanup. Run `playright gc` to apply it. Both work without a daemon. With `--json`, each kind reports logical bytes before collection, reclaimable bytes and bytes actually reclaimed. `playright doctor --json` includes the same preview under `disk`. Counts cover recorded data for the current runtime across workspaces. They exclude pre-existing files, the ownership index and filesystem overhead.

Each limit in `config.toml` is optional. The collector removes expired items first, then the oldest remaining items until the kind fits its total budget. Age uses file modification time or the private directory's modification time. Sizes are in MiB. Zero days expires eligible items immediately. Zero MiB leaves no budget. When `retention.frames.max_mb` is absent, the older `daemon.frame_cache_max_mb` applies with its original zero-means-unlimited behavior. An unreadable or invalid policy stops garbage collection.

- Test startup collects before taking a shared run lock. While a suite holds the lock, its runtime protects all results, including generated JSON and JUnit reports, body attachments, failure screenshots and comparison images. Exiting or being killed releases the lock.
- The daemon checks frame and log budgets during activity. During idle time it also collects expired checkpoints, private browser directories and orphaned scratch space. It skips pinned or busy sessions and removes evicted cold sessions from both session maps. An external collector leaves loaded checkpoints to the daemon.
- Only newly created outputs receive private ownership records. For regular files, the collector verifies the canonical location, device, inode and change time. The daemon log can grow in place, so it uses file identity and creation time and keeps its open descriptor when truncated. A legacy log stays in place and new output goes to `playrightd-current.log`.
- Each browser profile, download root and staging area is an exclusively created private directory. It is tracked as one unit, including files the browser creates inside it. The collector checks the directory identity, private permissions, owner marker and process liveness. Do not store personal files in these disposable directories. Active owners take priority over limits. Scratch files, temporary profiles and downloads left by dead owners are immediately eligible regardless of age.
- User exports, attachments supplied by path, saved auth profiles, screenshot baselines, explicit reporter destinations and arbitrary files inside `test-results/` are outside automatic retention. A collision with an unowned artifact gets a new name, except the runner's own fixed-name reports (`test-results/results.json`, `junit.xml`), which are replaced atomically in place. `playright gc` and the idle daemon sweep also reclaim stale `.playright-<pid>-*.tmp` files left by a killed writer and, when no daemon or run is active, the unrecorded top-level contents of `chrome-profile/` that an older daemon used directly. Legacy session checkpoints can be restored once, after which a session-specific subdirectory shadows the old data.

---

## 7. Post-Phase 3 Subsystems (v0.4.0–v1.4.0)

Subsequent releases extend the core daemon, CLI, and `@crewkit/playright` SDK with modular subsystems while preserving the single-daemon architecture, `0600` private storage, and zero-`innerHTML` local UI contracts:

### 7.1 Multi-Session Stdio MCP Server (`crates/playright-cli/src/mcp_server.rs`)
- Zero-dependency JSON-RPC 2.0 stdio server (`playright mcp --stdio`, protocol `2025-03-26` / `2024-11-05`) backed by the shared `playrightd` daemon.
- Exposes **23 tools** (MCP v2, `v1.3.0`) across session management (`browser_session_{create,list,close,pin}`), tab management (`browser_tab_{new,list,select,close}`), actions/batching/waits (`browser_{navigate,snapshot,click,fill,type,press,batch,wait_for,evaluate,screenshot}`), and telemetry/audits/export (`browser_{console,network,audit,export_test,ai_prompt}`).
- Enforces bounded 4 MiB stdin framing, a 32-session cap, a 16-tabs-per-session cap, 1..=32 step batch bounds and 1..=30,000 ms wait bounds, strict `http://`/`https://` URL validation (`explore_cmd::validate_http_url`) on `browser_navigate` / `browser_tab_new` / `browser_batch`, secret redaction (`trace_viewer::redact_ai_prompt_secrets`) across `browser_audit`, `browser_export_test`, and `browser_ai_prompt` (plus human URL redaction overridable via `PLAYRIGHT_MCP_SHOW_SECRETS=1`), and automatic EOF teardown of MCP-owned sessions.

### 7.2 Authenticated Remote TCP Daemon (`crates/playright-daemon/src/remote.rs`)
- `playright daemon start|run --listen <host:port>` (or `PLAYRIGHT_DAEMON_LISTEN`) serves the length-prefixed MessagePack/JSON wire protocol over TCP alongside the local Unix socket.
- Enforces mandatory 256-bit hex bearer authentication (`0600` `O_NOFOLLOW` `runtime_dir/remote.token` or `PLAYRIGHT_DAEMON_TOKEN`) with constant-time SHA-256 verification, a 5 s auth handshake timeout, a 128-connection cap, and a loopback-only bind guard (`--allow-remote-bind` required for non-loopback addresses).
- CLI commands and `@crewkit/playright` workers connect via `--remote tcp://<host>:<port>` / `PLAYRIGHT_REMOTE` + `--remote-token-file` / `PLAYRIGHT_REMOTE_TOKEN` without auto-spawning a local daemon; `playright daemon connect ssh://user@host[:port]` opens an argv-only local SSH port-forward.

### 7.3 iOS Simulator Safari Engine (`crates/playright-webkit/src/ios_driver.rs`)
- Adds `EngineKind::IosSafari` (`--engine ios-safari` / `ios`) on macOS, managed via `playright ios <list|boot|shutdown|open|screenshot>` (argv-only `xcrun simctl` with strict target/URL/path validation and bounded timeouts).
- `IosSafariDriver` pairs `simctl` lifecycle and Mobile Safari `openurl` sync with an isolated per-instance `WKWebView` helper (dedicated socket and POSIX SHM paths) configured for iOS viewport, DPR, user agent, touch, and safe-area emulation. Non-macOS targets compile cleanly and return `UnsupportedByEngine`.

### 7.4 Visual Review Studio & Cross-Viewport/Theme Matrix (`crates/playright-cli/src/visual_review.rs`, `test_runner.rs`)
- `playright test --matrix[=<spec>]` expands runnable projects across a Cartesian matrix of viewports (`desktop`, `tablet`, `mobile`, or custom `<W>x<H>`), color schemes (`light`, `dark`, `no-preference`), and engines (`chromium`, `webkit`, `ios-safari`) with a 64-cell safety cap, dependency-only setup preservation, and graceful non-macOS WebKit/iOS skipping.
- Workers receive `MatrixCellMeta` (`PLAYRIGHT_MATRIX_{CELL,VIEWPORT,THEME,ENGINE}`) and generate collision-free, traversal-safe baseline filenames (`<project>-<name>.png`).
- Visual diff runs atomically emit `test-results/.playright-visual.json` with backward-compatible optional `matrix` and `snapshot_name` metadata. `playright review` serves a loopback-only, CSP-hardened, zero-`innerHTML` web studio (Side-by-Side `[1]`, Swipe `[2]`, Onion Skin `[3]`, Diff `[4]`, and unified Matrix Grid `[5]`, plus `--json` agent output), backed by CSRF `Origin`/`Sec-Fetch-Site` checks, `Host` DNS-rebinding guards, workspace/backup symlink containment, and atomic baseline backups (`test-results/.playright-visual-backups/`) for full undo.

### 7.5 Built-In Quality Gates (`packages/test/src/audits/*`)
- Zero-dependency, dual-engine (Chromium + macOS WebKit) production quality matchers: `expect(page | locator).toPassAccessibilityAudit()` (16 deterministic WCAG 2.1 rules with open Shadow DOM traversal and strict-CSP safe execution), `expect(page).toMeetPerformanceBudget()` (Navigation/Paint Timing, buffered LCP, CWV session-window CLS, transfer/script bytes, request count), and `expect(page).toPassSecurityAudit()` (8 passive security/privacy checks with full URL secret redaction via `redact.ts`).
- `playright test --audit=<a11y,perf,security|all>` (and `use.audit`) runs bounded 15 s post-test audits on navigated pages and attaches `0600` retention-tracked `playright-audit.json` artifacts.

### 7.6 Flake History, Quarantine & Watch Mode (`crates/playright-cli/src/flakes_cmd.rs`, `watch_test.rs`)
- Every test run appends `flock`-protected, `0600` atomic records to `.playright/history.jsonl` (rotated to 200 runs, scoped per `[project/engine]` test ID). `playright flakes` computes 0–100 weighted flake scores, identifies `first_flaky_sha`, tracks recovered tests (`READY TO UNQUARANTINE` after 5 clean passes), and manages `.playright/quarantine.json`.
- Under `playright test --quarantine`, quarantined tests still execute and log history without failing the exit code or triggering `--max-failures`.
- `playright test --watch` (`watch_test.rs`) keeps `playrightd` warm with `spawn_blocking` mtime polling (150 ms debounce), excludes `outputDir`/artifacts to prevent loops, suppresses HTML report auto-open, and handles `Ctrl+C` cleanly.

### 7.7 Autonomous QA: Exploratory Bug Hunter & Test Generator (`crates/playright-cli/src/explore_cmd.rs`, `generate_cmd.rs`)
- `playright explore <url>` runs a bounded same-origin BFS crawl (`--max-pages`, `--max-depth`, `--include`/`--exclude`, `--as`, percent-decode-aware destructive-URL guard), detects console/network/image/overflow/a11y defects, supports `--audit <gates>`, `--engines <list>` (dual-engine YIQ visual drift via `playright-vision` with graceful non-macOS WebKit skip), and `--capture-bugs` (`0600` redacted WebP screenshots under `<out-dir>/bugs/`), and emits `report.json`, XSS-safe `index.html`, and optional `--emit-tests` specs.
- `playright generate "<prompt>"` compiles natural-language user journeys via a deterministic EN/FR parser by default, or an opt-in `--llm` / `--llm-model` planner (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, or `PLAYRIGHT_LLM_BASE_URL` for Ollama/OpenAI-compatible endpoints). Security guardrails enforce `http://`/`https://` URL validation, bounded HTTP timeouts and response size caps, full API key redaction, and strict action-step allowlisting so LLM output feeds into safe codegen and live `LocatorAction` verification rather than arbitrary JS emission.

### 7.8 Smart Test Selection & Deterministic Mock Vault (`crates/playright-cli/src/impact.rs`, `mock_cmd.rs`, `packages/test/src/mock-vault.ts`)
- `playright test --impacted [--base <ref>] [--impact-map <path>]` selects affected specs via a 4-layer engine: direct spec diffs (`git -z`, option-injection safe), transitive static ES/CJS import graph (cycle-guarded), passive `visitedRoutes` route-to-source mappings persisted in `flock`/`O_NOFOLLOW`/`0600` `.playright/impact-map.json`, and a config/lockfile full-suite safety net.
- `playright test --mock=record|replay|auto|off` (`use.mock`) captures and replays API traffic per test in atomic `0600` `.playright/mocks/<slug>-<hash8>.mock.json` vaults with UUID/timestamp/port canonicalization, FIFO replay, and URL/header/body secret redaction. `playright mock <list|inspect|verify|clean>` inspects vaults and runs an automated secret-leak scanner (`verify`).

### 7.9 Time-Travel Debugger & Redacted AI Prompt Exporter (`crates/playright-cli/src/trace_viewer.rs`, `packages/test/src/tracing.ts`)
- `packages/test/src/tracing.ts` enriches Playwright Trace Viewer v7 `.zip` archives with synchronized frame timestamps, locator bounding-box/highlight metadata, DOM/ARIA snapshots, console, and network events while redacting sensitive headers/tokens.
- `playright show-trace` renders a CSP-hardened, zero-`innerHTML` frame-by-frame time-travel scrubber with synchronized screenshot, locator highlight overlay, console, network, and DOM panels, plus a 1-click **"Copy Prompt for AI"** exporter (`build_ai_prompt_markdown` + `redact_ai_prompt_secrets`) that generates a deterministic, secret-scrubbed Markdown debugging bundle.

### 7.10 Unified Regression Diff Engine (`crates/playright-cli/src/compare_cmd.rs`)
- `playright compare <base> <head>` compares two result directories (auto-loading `results.json`, root/per-test `playright-audit.json`, and `.playright-visual.json`) or two `results.json` files keyed by canonical test ID (`file :: title [project]`).
- Detects status regressions, fixed/added/removed tests, flaky transitions (`--ignore-flaky`), duration regressions (`--duration-threshold-pct` default `25.0`, `--min-duration-delta-ms` default `100`, guarded against `base == 0`/NaN/Inf), WCAG a11y and passive security diffs, CWV performance regressions (`--perf-threshold-pct` default `15.0`, CLS delta `>= +0.05`), and visual diffs.
- Scrubs all URLs, error messages, and audit findings via `trace_viewer::redact_ai_prompt_secrets`; writes `--out <path>` atomically with `0600` permissions and symlink rejection; emits terminal, camelCase `--json` (`CompareReport`), or PR-ready `--markdown` output with `--fail-on-regression` exit-code gating.

### 7.11 Mission Control v2 (`crates/playright-cli/src/watch.rs`)
- `playright watch` serves a loopback-only, zero-`innerHTML` web dashboard (`Content-Security-Policy`, `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`) protected by a loopback `Host` DNS-rebinding guard (`403`), mandatory per-session bearer auth (`X-PlayRight-Token` / `pr_watch_tok` cookie: `401` missing, `403` invalid), same-origin `Origin` checks + `Content-Type: application/json` (`415`) on `POST`, and `validate_session_id` (`400`).
- Provides live takeover and inspection endpoints: `POST /api/navigate` (strict `http://`/`https://` validation), `POST /api/press` (bounded 1..=64 char key), `POST /api/pin` & `POST /api/unpin` (`Command::SetPinned`), `GET /api/console` & `GET /api/network` (redacted via `redact_ai_prompt_secrets`), and `POST /api/export-test` (`Command::ExportTest`, redacted `@crewkit/playright` spec), alongside existing `/api/overview`, `/api/session`, `/api/frame`, `/api/ai-prompt`, and `/api/action`.

### 7.12 Turnkey CI & PR Summary Generator (`crates/playright-cli/src/ci_summary_cmd.rs`)
- `playright ci-summary [results_dir]` (offline, default `test-results`) aggregates `results.json`, `playright-audit.json` (root + per-test attachments), `.playright-visual.json`, `.playright-heal.json`, and an optional `--base <base_dir>` regression diff (`compare_cmd::compare_runs`) into a secret-redacted `CiSummaryReport` (`redact_ai_prompt_secrets`).
- Enforces atomic `0600` writes with symlinked-parent/target rejection for `--out <path>`, symlink rejection (`symlink_metadata` + `O_NOFOLLOW`) when appending to `$GITHUB_STEP_SUMMARY` (`--step-summary`), and `--fail-on-regression` exit-code gating; integrated with `action.yml` v2 (strictly passing all inputs via `env:` with zero `${{ inputs.* }}` shell interpolation).
