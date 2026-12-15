# PlayRight Release Benchmarks

This directory holds PlayRight's reproducible release benchmark methodology and archived per-release reports (`vX.Y.Z.md` / `vX.Y.Z.json`).

Every published report is generated directly by [`scripts/benchmark-release.mjs`](../../scripts/benchmark-release.mjs) from a `--release` build without `nice` throttling, with full hardware and runtime disclosure. See [METHODOLOGY.md](./METHODOLOGY.md) for the exact measurement rules and caveats.

## Quick Start

### 1. Build a release binary and SDK

```bash
make build
```

### 2. Run the release benchmark harness

```bash
# Default: all suites, 3 runs (median/min/max/p95), 4 workers, warm daemon
make bench-release
```

Pass custom flags via `BENCH_ARGS` or invoke the script directly:

```bash
# Compare PlayRight side-by-side against upstream Playwright on trials/realistic-suite
node scripts/benchmark-release.mjs \
  --suite realistic \
  --runs 3 \
  --workers 4 \
  --engines both \
  --compare-playwright \
  --out-json docs/benchmarks/v0.3.17.json \
  --out-md docs/benchmarks/v0.3.17.md

# Or via make:
make bench-release BENCH_ARGS="--compare-playwright --out-md docs/benchmarks/v0.3.17.md --out-json docs/benchmarks/v0.3.17.json"

# Inspect resolved environment metadata & warnings without running anything:
node scripts/benchmark-release.mjs --dry-run
```

> **Optional Playwright baseline**: To enable `--compare-playwright`, install `@playwright/test` and its browsers inside `trials/realistic-suite/` once:
>
> ```bash
> cd trials/realistic-suite && npm install && npx playwright install chromium webkit
> ```

## CLI Flags

| Flag | Default | Description |
| --- | --- | --- |
| `--suite <realistic\|snapshot\|all>` | `all` | Which benchmark suite(s) to execute |
| `--runs <N>` | `3` | Number of measured runs per target (reports `median`, `min`, `max`, `p95`) |
| `--workers <N>` | `4` | Worker concurrency passed to `playright test` and `playwright test` |
| `--engines <chromium\|webkit\|both>` | `both` (macOS), `chromium` (Linux) | Browser engine project(s) for `trials/realistic-suite` |
| `--daemon-mode <warm\|cold>` | `warm` | Warm persistent `playrightd` vs cold-start daemon per run |
| `--compare-playwright` | `false` | Run upstream `npx playwright test` side-by-side with identical flags |
| `--playright <path>` | `target/release/playright` | Path to the PlayRight binary under test |
| `--interval-ms <N>` | `200` | Process-tree RSS sampling interval in milliseconds |
| `--out-json <path>` | _(stdout only)_ | Write structured JSON report (schema v1) |
| `--out-md <path>` | _(stdout only)_ | Write Markdown comparison table report |
| `--dry-run` | `false` | Print resolved plan, environment metadata, and warnings without running |

## Archived Per-Release Reports

Per-release reports are archived in this directory as `docs/benchmarks/vX.Y.Z.md` (with optional machine-readable `docs/benchmarks/vX.Y.Z.json`) when cutting a release:

| Release | Date | Platform | Report |
| --- | --- | --- | --- |
| _Upcoming_ | — | — | Run `make bench-release BENCH_ARGS="--compare-playwright --out-md docs/benchmarks/vX.Y.Z.md --out-json docs/benchmarks/vX.Y.Z.json"` on a clean release build to archive. |

## Related Suites

- [`trials/realistic-suite/`](../../trials/realistic-suite/README.md) — Self-contained "Acme Tasks" E2E application and Playwright test suite (zero external network, deterministic fixtures).
- [`bench/parallel-agents/`](../../bench/parallel-agents/README.md) — Multi-agent concurrency, memory, CPU, and process-leak benchmark harness.
- `make bench-snapshot` — Standalone strict 35ms Retina 2560x1600 WKWebView snapshot latency gate (`crates/playright-cli/tests/phase3_acceptance.rs`).
