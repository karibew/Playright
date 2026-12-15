---
title: WebKit, Platforms & Security
description: Native macOS WKWebView architecture, macOS 14+ native proxy layer, macOS/Linux/WSL2 platform support, and PlayRight's local security model.
navOrder: 7
---

# WebKit, Platforms & Security

## Native macOS WebKit (`WKWebView`)

Instead of downloading a ~400 MB third-party WebKit fork, PlayRight ships a **`336 KB`** Swift 6 helper (`playright-webkit`) on macOS that loads Apple's system **`WebKit.framework`** and **JavaScriptCore** directly from the macOS `dyld` shared cache.

### Key Architectural Highlights

- **Lazy Launch (`0 MB` when unused)**: If your sessions or tests only use Chromium, `playright-webkit` never starts. WebKit-only runs measure **201.3 MB RSS** across 4 live `WKWebView` contexts.
- **Zero Dock Icon & Zero Focus Stealing**: Runs with `NSApplication.setActivationPolicy(.prohibited)` in headless offscreen buffered `NSWindow` hosts so Retina `2.0x` typography, CSS `:hover`, and `requestAnimationFrame` run cleanly without stealing focus.
- **12 ms Retina Captures via POSIX Shared Memory**: `WKWebView.takeSnapshot` writes raw RGBA frames into a locked 4-slot 32 MB POSIX `shm_open` (`O_CREAT | O_EXCL` + eager Darwin `shm_unlink`) ring. Rust reads, overlays `@refs`, and encodes WebP with zero Base64/PNG round-trips.
- **Genuine `isTrusted === true` Input**: Synthesizes AppKit `NSEvent` pointer and keyboard events and hooks `WKUIDelegate` file panels so React 19 controlled inputs, Radix UI menus, `Escape` handlers, and `<input type="file">` uploads behave identically to real Safari.
- **Dual-Engine Visual Parity (`playright diff-engines`)**: Run Chromium and macOS `WKWebView` side by side on the same URL and auth profile (`--engine both`), then run `playright diff-engines --threshold 0.15` to get Rust YIQ pixel diffs and exact element bounding-box shifts (`dx`/`dy`).
- **iOS Simulator Safari (`--engine ios-safari`)**: On macOS, `playright ios <list|boot|shutdown|open|screenshot>` manages Simulator devices via argv-only `xcrun simctl`, and `--engine ios-safari` pairs Mobile Safari lifecycle with isolated `WKWebView` iOS emulation (viewport, DPR, UA, touch, safe-area). Non-macOS targets return `UnsupportedByEngine` and `--matrix` / `explore --engines` gracefully skip WebKit/iOS on Linux.
- **Authenticated Remote TCP Daemon**: Run `playright daemon start --listen 127.0.0.1:9444` (256-bit hex bearer token in `0600` `remote.token`, constant-time SHA-256 verification, `--allow-remote-bind` required for non-loopback) and connect from any CLI/SDK client via `--remote tcp://<host>:<port>` or `playright daemon connect ssh://user@host`.

### Native Proxy Network Layer (macOS 14+)

On macOS 14+, each WebKit context starts an authenticated loopback HTTP/1.1 + `CONNECT` + WebSocket proxy configured via `WKWebsiteDataStore.proxyConfigurations` (`allowFailover = false`):

- **Intercepts below JavaScript**: Covers images, stylesheets, scripts, `<form>` POSTs, `sendBeacon`, `EventSource`, dedicated workers, subframes, and navigations — not just `fetch`/`XHR`.
- **Credential & Header Isolation**: `extraHTTPHeaders` and `httpCredentials` are injected by the proxy without exposing them to page JavaScript on non-loopback `http://` hosts (including RFC 6761 `*.localhost`).
- **Offline Emulation**: `context.setOffline(true)` works natively on macOS 14+ WebKit via the context proxy.
- **Automatic Fallback**: Because macOS `Network.framework` hard-bypasses bare loopback hosts (`127.0.0.1`, `localhost`, `::1`), bare loopback requests, `https://` `fetch`/`XHR`, and macOS < 14 fall back seamlessly to the JS wrapper (`https://` `CONNECT` tunnels pass through transparently).

### WebKit Emulation & Engine-Specific Limits

| Capability | Chromium | macOS WebKit (`WKWebView`) |
| :--- | :--- | :--- |
| `emulateMedia` (`media`, `colorScheme`, `reducedMotion`, `forcedColors`, `contrast`) | Supported | Supported |
| `locale` / `timezoneId` (`Accept-Language`, `navigator.languages`, `Intl`, `Date`, Web Workers) | Supported | Supported |
| `grantPermissions` / `clearPermissions` | Supported | Supported |
| `setOffline` & `httpCredentials` | Supported | Supported (macOS 14+ native proxy) |
| Cross-origin iframes (`frame.*`, nested `parentFrame()`) | Supported (CDP OOPIF) | Supported (`WKFrameInfo`) |
| `page.pdf()`, `newCDPSession()`, `newBrowserCDPSession()`, `startTracing()`, `setGeolocation()`, `userAgent`, `isMobile`, `hasTouch` | Supported | Rejects with `UnsupportedByEngine` |
| Response body size limits | Full body while on same document | Up to 8 MB per `fetch`/`XHR` response (32 MB in-flight cap; 1.5 s idle / 2 s total stream cutoff) |

## Platform Support

| Platform | Binary | Chromium (`chrome-headless-shell`) | WebKit |
| :--- | :--- | :--- | :--- |
| **macOS (Apple Silicon & Intel)** | ~11 MB Rust binary + 336 KB Swift 6 helper | Supported (pinned release build, SHA-256 verified) | Supported (system `WebKit.framework`; native proxy on macOS 14+) |
| **Linux (`x86_64` & `arm64`)** | ~11 MB dynamically linked glibc binary | Supported (pinned release build, SHA-256 verified) | Unavailable (macOS-only) |
| **WSL2 (Linux on Windows)** | Uses Linux glibc binary | Supported (headless Chromium works; `--headed` requires WSLg) | Unavailable (macOS-only) |
| **Native Windows** | Roadmap ([#85](https://github.com/karibew/Playright/issues/85)) | Planned | Planned |

### Managed Chromium Pinning

Each PlayRight release pins an exact `chrome-headless-shell` build and per-platform archive SHA-256. The first daemon start downloads and verifies it once into `~/.playright/browsers/` (isolated `PLAYRIGHT_RUNTIME_DIR` daemons reuse `~/.playright/browsers/` without re-downloading). Set `PLAYRIGHT_SKIP_BROWSER_DOWNLOAD=1` to use a system Chrome/Chromium install instead, or run `playright install chromium --latest` for Chrome for Testing's latest Stable.

Headless Chromium runs with software rendering by default (`gpu = false`), dropping the ~250 MB GPU process. Re-enable GPU acceleration with `PLAYRIGHT_CHROME_GPU=1` or `[engines.chromium] gpu = true` in `~/.playright/config.toml`; headed browsers always use the GPU.

## Security Model

PlayRight enforces defense-in-depth defaults for local developer and multi-agent environments:

### 1. Least-Privilege Runtime & Peer-PID Isolation
- `playrightd` runs with `umask(0o077)` and a `flock` singleton lock (`daemon-instance.lock`), enforcing `0700` on `~/.playright/` and `0600` on `playrightd.sock`, `workers.sock`, `servers.sock`, `top.sock`, Auth Vault profiles (`profiles/*.json`), and hibernated tab checkpoints.
- Leased test sessions use 128-bit CSPRNG IDs (`test-<32 hex>`) and enforce kernel `peer_cred().pid()` ownership across commands, child popups, and `close --all`.
- Session IDs are strictly validated (`^[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}$`) to prevent path traversal.
- Detached `playright __reaper` processes guarantee that neither browsers nor `webServer` process groups outlive a `SIGKILL`ed daemon or test runner.

### 2. Secret Redaction
- **CLI & MCP Human Output**: Secret-looking URL query parameters (`token`, `code`, `key`, `*_token`, etc.) are automatically redacted (`?token=[REDACTED]`). Pass `--show-secrets` (or `PLAYRIGHT_MCP_SHOW_SECRETS=1` for MCP) to inspect raw values. Machine-readable `--json`, `eval` results, and locator values are never altered.
- **Failure Capsules & Telemetry**: Network failures report method, URL, and status — never request headers or POST bodies unless explicitly requested (`request.headers()`, `postData()`, `playright network`).
- **Password & Recorder Masking**: `input[type="password"]` values are masked (`••••`) in Context Capsules, and `playright record` / `export-test` replace password, OTP, credit-card, and URL credentials with `secret("PLAYRIGHT_...")` environment lookups.
- **Trace Archives & AI Prompt Export**: `trace.zip` recordings and the 1-click **"Copy Prompt for AI"** exporter in `playright show-trace` automatically scrub sensitive headers, cookies, tokens, and URL credentials.
- **Mock Vault & LLM Guardrails**: `playright mock verify` scans `.playright/mocks/` and exits non-zero on any unredacted secret. Opt-in `playright generate --llm` validates `PLAYRIGHT_LLM_BASE_URL` strictly to `http://`/`https://`, enforces bounded timeouts and response caps, redacts API keys across all outputs, and allowlists LLM-planned steps through safe codegen.

### 3. Loopback-Only Local Servers & `CSP: sandbox`
- All local HTTP servers (`playright show-report`, `playright show-trace`, `playright review`, `playright test --ui`, and `playright watch`) bind to loopback (`127.0.0.1`) by default.
- `playright show-report` and `playright show-trace` enforce strict path-traversal guards, zip-slip / decompression-bomb caps (`10,000` entries, `64 MiB` per entry, `256 MiB` total), XSS-safe JSON embedding, and serve untrusted attachment/resource routes (`/data/*`, `/resources/*`) with **`Content-Security-Policy: sandbox`**.
- `playright review` enforces zero-`innerHTML` DOM rendering, CSRF `Origin`/`Sec-Fetch-Site` checks, `Host` DNS-rebinding guards, and strict workspace/backup symlink containment.
- `playright watch` requires a per-session bearer token, and `playright test --ui` enforces CSRF guards and flag-injection validation on all test-run requests.
- `playright install` and `playright upgrade` verify SHA-256 checksums and invoke Python in isolated mode (`python3 -I`) when extracting archives to prevent local module shadowing.
