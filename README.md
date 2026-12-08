# PlayRight

> **Because we do things Right.**
> Ultra-lightweight, agent-native browser automation runtime and zero-cold-start E2E test runner for macOS and CI.

PlayRight is built to replace Playwright when running 10–20+ parallel AI agent sessions and end-to-end test workers on a single machine—preserving full visual fidelity (annotated screenshots, CSS layout verification, Safari/Chrome parity) without exhausting RAM or wasting LLM round-trips.

---

## Why PlayRight Exists

Playwright was designed for standalone human-authored test scripts. When 15 AI coding agents run Playwright (or Playwright MCP) in parallel on a laptop:

- Every session spawns its own Node.js server and its own full Chromium browser instance (`Browser` + `GPU` + `Network` + `Utility` + `Renderer` processes).
- Agents spend ~90% of wall-clock time *thinking* between actions while idle renderers sit pinned in RAM.
- Blind DOM dumps burn tens of thousands of tokens per step, while `networkidle` hangs on Vite/Next.js HMR sockets.

PlayRight flips the architecture into a single shared Rust daemon (`playrightd`) with memory-budgeted tab hibernation, agent-native vision capsules, and a zero-cold-start `@playright/test` runner.

| Dimension | Playwright + MCP | PlayRight |
| :--- | :--- | :--- |
| **Process Model** | *N* Node servers + *N* full browser instances | **1** Rust daemon (`playrightd`) + shared engine contexts |
| **RAM (15 parallel sessions)** | ~6–10 GB | **< 650 MB** (LRU Hot/Cold tab hibernation) |
| **Session Open Latency** | ~2,000–5,000 ms cold boot | **< 20 ms** (pre-warmed standby context) |
| **Agent Vision & Context** | 40k-token raw DOM or plain PNG + blind clicks | **Context Capsule**: WebP Set-of-Mark (`@1..@N`) + compact refs + console/HTTP error deltas |
| **Multi-step Forms** | 1 LLM turn per click/fill | **Action Batching** (`playright do '...' --snap`) in 1 turn |
| **HMR / Dev Servers** | `networkidle` stalls on HMR WebSockets | **Smart HMR-aware Settle** (ignores dev sockets/analytics) |
| **Engines** | ~1.2 GB custom downloaded browsers | **Dual-Engine**: shared Chromium/Chrome + zero-download macOS `WKWebView`/Metal |
| **E2E Test Runner** | Re-boots browsers on `npx playwright test` | **`@playright/test`** connects to warm `playrightd` (~0 ms cold start) |

---

## High-Level Architecture

```text
+-----------------------------------+     +-----------------------------------+
|  AI Agents (CLI / Skill / MCP)    |     |  @playright/test (TS SDK / Worker)|
|  `playright open / snap / do`     |     |  `playright test`                 |
+-----------------+-----------------+     +-----------------+-----------------+
                  |    Unix Domain Socket (~/.playright/playrightd.sock)      |
                  |    Length-prefixed MessagePack (CLI) or JSON (TS)         |
                  +-----------------------------+-----------------------------+
                                                |
                                                v
+-----------------------------------------------------------------------------+
|                          playrightd (Rust Daemon)                           |
|  - Session Resolver & Context Isolation     - Hot/Cold LRU Tab Hibernator   |
|  - HMR-Aware Actionability & Smart Settle   - Action Batching & Recorder    |
|  - Set-of-Mark Compositor & WebP/Diff Engine- Telemetry Delta RingBuffer    |
+------------------------+-----------------------------------+----------------+
                         | CDP Pipe (FD 3/4)                 | Unix Socket + POSIX Shm
                         v                                   v
         +-------------------------------+   +--------------------------------+
         |  Shared Chromium Instance     |   |  playright-webkit (Swift 6)    |
         |  (Multi-BrowserContext Pool)  |   |  Native WKWebView + Metal      |
         +-------------------------------+   +--------------------------------+
```

```mermaid
flowchart TD
    Agent["AI Agents (CLI / MCP)"] -->|Unix Socket / MsgPack| Daemon["playrightd (Rust Daemon)"]
    Runner["@playright/test Workers"] -->|Unix Socket / JSON| Daemon
    Daemon -->|CDP Pipe| Chromium["Shared Chromium (Multi-Context)"]
    Daemon -->|Socket + POSIX Shm| WebKit["playright-webkit (Swift WKWebView + Metal)"]
    Daemon --> Vision["playright-vision (SoM WebP + Pixel Diff)"]
    Daemon --> Hibernator["Hot/Cold Tab Pool (~/.playright/hibernated)"]
```

---

## Planned Monorepo Layout

```text
PlayRight/
├── Cargo.toml                  # Rust workspace manifest
├── ARCHITECTURE.md             # Master system architecture & wire/memory contracts
├── README.md
├── crates/
│   ├── playright-protocol/     # IPC frames, command/response schemas, ErrorCode enum
│   ├── playright-engine/       # BrowserEngine async trait & shared engine types
│   ├── playright-cdp/          # Raw zero-port CDP pipe transport & Chromium process manager
│   ├── playright-vision/       # Set-of-Mark compositor, WebP encoding, YIQ visual pixel diff
│   ├── playright-daemon/       # `playrightd`: session manager, hibernator, settle, telemetry
│   └── playright-cli/          # `playright` static binary (CLI client, test coordinator, MCP stdio)
├── swift/
│   └── playright-webkit/       # Swift 6 Package: headless WKWebView + Metal snapshotter + IPC
├── packages/
│   └── test/                   # `@playright/test` TypeScript SDK, locators, assertions, reporters
├── skills/
│   └── playright/              # Agent `SKILL.md` for optimal CLI & vision workflows
└── docs/
    └── specs/
        ├── phase-1-core-daemon-and-agent-cli.md
        ├── phase-2-e2e-test-runner-and-recorder.md
        └── phase-3-webkit-native-dual-engine.md
```

---

## Specification Index

1. [**Master Architecture (`ARCHITECTURE.md`)**](ARCHITECTURE.md) — System boundaries, binary/JSON IPC protocol, session identity & isolation, Hot/Cold tab hibernation state machine, and configuration reference.
2. [**Phase 1 Spec — Core Daemon, Shared Chromium & Agent CLI (`v0.1`)**](docs/specs/phase-1-core-daemon-and-agent-cli.md) — `playrightd` lifecycle, raw CDP pipe transport, HMR-aware smart settle, Set-of-Mark WebP vision pipeline, Telemetry Delta capsules, Action Batching (`playright do`), Auth Profile Vault, CLI surface, and `SKILL.md`.
3. [**Phase 2 Spec — `@playright/test` Runner & Session-to-Test Recorder (`v0.2`)**](docs/specs/phase-2-e2e-test-runner-and-recorder.md) — Zero-cold-start TS worker protocol, Playwright-compatible API (`test`, `expect`, `Locator`), engine-side locator/assertion polling, native Rust visual regression, agent failure capsules, and `playright export-test`.
4. [**Phase 3 Spec — Native macOS `WKWebView` Dual-Engine (`v0.3`)**](docs/specs/phase-3-webkit-native-dual-engine.md) — `BrowserEngine` trait contract, `playright-webkit` Swift 6 helper, offscreen Metal snapshot pipeline over POSIX shared memory, trusted `NSEvent`/`CGEvent` synthesis, and `--engine both` cross-browser visual diffing.
