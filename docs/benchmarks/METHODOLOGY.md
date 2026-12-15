# PlayRight Benchmark Methodology

PlayRight's benchmark numbers are treated as a contract with users. This document defines how release benchmarks are measured, what is included in every number, and what invalidates a run.

## 1. Suites Covered

The release harness (`scripts/benchmark-release.mjs`) measures two complementary workloads:

1. **Realistic E2E Suite (`--suite realistic`)**
   Runs [`trials/realistic-suite/`](../../trials/realistic-suite/README.md) — the self-contained "Acme Tasks" multi-page web app served by a local `node:http` server with zero external network access (no CDNs, fonts, or analytics). It exercises authentication setup, storage state, forms, dialogs, network route interception, iframes, file uploads/downloads, API requests, visual regression, and multi-context collaboration across `chromium` and (on macOS) `webkit`.
2. **Retina Snapshot Latency (`--suite snapshot`, macOS only)**
   Runs `cargo test --release -p playright-cli --test phase3_acceptance test_retina_snapshot_strict_35ms_budget -- --ignored --nocapture`, which measures warm shared-memory 2560x1600 Retina WKWebView Set-of-Marks (SoM) + WebP snapshot latency against the strict `<= 35 ms` budget. On Linux, this suite is skipped cleanly and recorded as `skipped: true`.

## 2. Build Profile & Scheduling Requirements

- **Release builds only**: Publishable numbers must come from `cargo build --release` (`target/release/playright`). If the harness detects a `target/debug/` binary, it emits a loud stderr warning and embeds a `[!WARNING]` banner in the generated Markdown report.
- **No `nice` throttling**: Running under `nice > 0` depresses CPU scheduling priority and inflates both wall-clock time and snapshot latency. `test_retina_snapshot_strict_35ms_budget` refuses to run under `nice > 0`, and `scripts/benchmark-release.mjs` inspects `ps -o nice= -p <pid>` and warns loudly whenever `nice > 0`.
- **Quiet machine**: Run benchmarks one at a time with no concurrent builds, heavy test runs, or background CPU contention.
- **Clean git state**: Publishable release reports should be captured on a clean checkout of the release commit/tag. Uncommitted changes are recorded as `gitDirty: true` in the report metadata.

## 3. Warm vs. Cold Daemon Lifecycle

PlayRight is architected around a persistent shared daemon (`playrightd`) that keeps browser pools warm across CLI and test invocations.

- **Isolation**: The harness creates a dedicated short temporary directory (`/tmp/prb-XXXXXX`, respecting the 104-byte macOS Unix domain socket path limit) and sets `PLAYRIGHT_RUNTIME_DIR` so benchmark runs never collide with a developer's active daemon.
- **Warm mode (`--daemon-mode warm`, default)**: Starts `playrightd` once via `playright daemon start` before the measured iterations for an engine, matching normal day-to-day developer and agent usage.
- **Cold mode (`--daemon-mode cold`)**: Stops `playrightd` via `playright daemon stop` before and after every iteration, capturing full cold daemon + browser startup cost inside each wall-clock measurement.
- **Clean teardown**: The harness always stops its isolated daemon with `playright daemon stop` (and kills only exact child PIDs on `SIGINT`/`SIGTERM`). It never invokes `pkill` or `killall`.

## 4. Multi-Run Statistics

Every target is executed `--runs N` times (default `3`). For each metric (wall-clock milliseconds, peak RSS MiB, and snapshot latency milliseconds), the harness records all raw samples and computes:

- **Median (headline metric)**: 50th percentile — resilient to single-run OS jitter or Spotlight/background spikes.
- **Min / Max**: Observed range across runs.
- **p95**: 95th percentile using linear interpolation (NIST / R-7 method: `idx = 0.95 * (n - 1)`).

## 5. Peak RSS Accounting

To ensure an honest memory comparison between PlayRight and Playwright:

- During every run, the harness polls `ps -A -ww -o pid=,ppid=,pgid=,rss=,command=` every `--interval-ms` milliseconds (default `200 ms`).
- For **PlayRight**, each sample sums RSS across the `playright test` process tree **plus** the isolated `playrightd` daemon (read from `$PLAYRIGHT_RUNTIME_DIR/playrightd.pid`) and all of its descendant browser processes (`chrome-headless-shell`, `playright-webkit`, WebContent/GPU helpers). If PlayRight's JSON reporter also reports `daemonTotalRssMb`, the higher of the two is recorded.
- For **Playwright**, each sample sums RSS across the `npx playwright test` process tree and all spawned worker and browser processes.

Note that `ps` RSS includes shared libraries counted per process (standard resident set size, not PSS), so absolute RSS values reflect the OS's standard RSS accounting consistently for both runners.

## 6. Side-by-Side Playwright Parity (`--compare-playwright`)

When `--compare-playwright` is enabled, both runners execute against the exact same configuration and environment:

- Same directory and app: `trials/realistic-suite/` (`playwright.config.ts`).
- Same browser project: `--project=chromium` or `--project=webkit` (each running its `setup` dependency).
- Same concurrency: `--workers=<N>` (default `4`).
- Same structured reporter: `--reporter=json`.
- Pinned environment in `playwright.config.ts`: `locale: 'en-US'`, `timezoneId: 'UTC'`, `colorScheme: 'light'`, local `node:http` server on `127.0.0.1`.
- Same iteration count (`--runs N`) on the same machine in the same session.

Speedup is reported as `playwright_median_wall_ms / playright_median_wall_ms`, and RSS ratio as `playwright_median_peak_rss_mb / playright_median_peak_rss_mb`.

## 7. Hardware & Environment Disclosure

Every JSON and Markdown report automatically embeds:

- PlayRight version (from `Cargo.toml`), short & full git SHA, dirty flag, and build profile (`release` vs `debug`).
- OS name/version, architecture, CPU model, logical core count, and total RAM (GiB).
- Process niceness (`nice=0` expected).
- Node.js version, Bun version (if installed), and `@playwright/test` version (when `--compare-playwright` is used).
- Exact CLI flags and a copy-pasteable reproduction command.

## 8. Archiving Per-Release Reports

When publishing release `vX.Y.Z`:

1. Build on a clean checkout: `make build`
2. Run without `nice`:
   ```bash
   node scripts/benchmark-release.mjs \
     --suite all \
     --runs 3 \
     --workers 4 \
     --compare-playwright \
     --out-json docs/benchmarks/vX.Y.Z.json \
     --out-md docs/benchmarks/vX.Y.Z.md
   ```
3. Verify the report has zero warnings and all suites report `PASS`.
4. Add a row to the table in [`docs/benchmarks/README.md`](./README.md) linking to `vX.Y.Z.md`.
5. **Headline `README.md` figures**: Never update benchmark figures in the root `README.md` automatically; they are updated only with explicit agreement and solely from verified `--release` measurements.
