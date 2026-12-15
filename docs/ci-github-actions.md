# GitHub Actions CI Guide

PlayRight ships an official composite GitHub Action (`action.yml`) at the root of `karibew/Playright`. It installs the `playright` CLI (and `playright-webkit` on macOS) plus the bundled `@crewkit/playright` SDK, verifies the release archive against `SHA256SUMS` before extraction, caches `~/.playright/browsers` with `actions/cache@v4`, and optionally runs `playright test`.

## Supported Runners

| Runner | Target | Engines |
| --- | --- | --- |
| `ubuntu-latest` | `x86_64-unknown-linux-gnu` | Chromium |
| `ubuntu-24.04-arm` | `aarch64-unknown-linux-gnu` | Chromium |
| `macos-15` | `aarch64-apple-darwin` | Chromium + native WebKit |
| `macos` (`x86_64`) | `x86_64-apple-darwin` | Chromium + native WebKit |

## Inputs & Outputs

### Inputs

| Input | Default | Description |
| --- | --- | --- |
| `version` | `latest` | PlayRight version to install (`latest`, `v0.3.17`, or `0.3.17`). |
| `cache-browsers` | `'true'` | Cache `~/.playright/browsers` keyed by `runner.os`, `runner.arch`, and the resolved PlayRight version. |
| `install-browsers` | `'false'` | Pre-warm the managed Chromium headless shell via `playright install chromium`. When `false`, PlayRight auto-downloads `chrome-headless-shell` on first run. |
| `run` | `''` | Optional arguments passed directly to `playright test` (e.g. `--reporter=github` or `--shard=1/4`). Leave empty to only install PlayRight. |
| `working-directory` | `'.'` | Working directory used when `run` is set. |
| `github-token` | `${{ github.token }}` | Token used to avoid GitHub API rate limits when resolving `latest` or downloading release assets. |

### Outputs

| Output | Description |
| --- | --- |
| `version` | Resolved PlayRight release tag (e.g. `v0.3.17`). |
| `binary-path` | Absolute path to the installed `playright` binary. |

The action also adds the install directory to `$GITHUB_PATH` and exports `PLAYRIGHT_TEST_PKG_DIR` to `$GITHUB_ENV` so subsequent steps can invoke `playright` directly.

---

## 1. Single-Job CI (GitHub Annotations + HTML Report on Failure)

Runs your E2E suite on Linux with inline PR failure annotations (`github` reporter) and uploads `playwright-report/` when a test fails.

```yaml
name: E2E Tests

on:
  push:
    branches: [main]
  pull_request:

jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4

      - uses: actions/setup-node@v4
        with:
          node-version: "22"

      - name: Install dependencies
        run: npm ci

      - name: Run PlayRight tests
        uses: karibew/Playright@v0.4.0
        with:
          version: latest
          cache-browsers: "true"
          run: --reporter=github,html

      - name: Upload HTML report on failure
        if: failure()
        uses: actions/upload-artifact@v4
        with:
          name: playright-html-report
          path: playwright-report/
          retention-days: 14
```

---

## 2. Sharded Matrix CI with `blob` + `merge-reports`

Splits tests across 4 parallel runners using `--shard`, uploads each shard's `blob-report/` archive, then merges all blobs into a single HTML report and emits unified `github` PR annotations in a fast, offline `merge-reports` job (no browser needed).

```yaml
name: E2E Tests (Sharded)

on:
  push:
    branches: [main]
  pull_request:

jobs:
  test:
    runs-on: ubuntu-latest
    strategy:
      fail-fast: false
      matrix:
        shardIndex: [1, 2, 3, 4]
        shardTotal: [4]
    steps:
      - uses: actions/checkout@v4

      - uses: actions/setup-node@v4
        with:
          node-version: "22"

      - name: Install dependencies
        run: npm ci

      - name: Run PlayRight shard ${{ matrix.shardIndex }}/${{ matrix.shardTotal }}
        uses: karibew/Playright@v0.4.0
        with:
          cache-browsers: "true"
          run: --shard=${{ matrix.shardIndex }}/${{ matrix.shardTotal }} --reporter=blob

      - name: Upload blob report
        if: ${{ !cancelled() }}
        uses: actions/upload-artifact@v4
        with:
          name: blob-report-${{ matrix.shardIndex }}
          path: blob-report/
          retention-days: 1

  merge-reports:
    if: ${{ !cancelled() }}
    needs: [test]
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4

      - name: Setup PlayRight
        uses: karibew/Playright@v0.4.0
        with:
          cache-browsers: "false"

      - name: Download blob reports
        uses: actions/download-artifact@v4
        with:
          path: all-blob-reports
          pattern: blob-report-*
          merge-multiple: true

      - name: Merge reports into HTML + GitHub annotations
        run: playright merge-reports --reporter=html,github all-blob-reports

      - name: Upload merged HTML report
        if: always()
        uses: actions/upload-artifact@v4
        with:
          name: playright-html-report
          path: playwright-report/
          retention-days: 14
```

> [!TIP]
> `playright merge-reports` runs completely offline without starting `playrightd` or downloading a browser, so `cache-browsers: "false"` keeps the merge job fast.

---

## 3. Dual-Engine CI (Linux Chromium + macOS WebKit)

Runs Chromium tests on fast Linux runners and native WebKit tests on `macos-15` in parallel.

```yaml
name: E2E Tests (Dual Engine)

on:
  push:
    branches: [main]
  pull_request:

jobs:
  test:
    strategy:
      fail-fast: false
      matrix:
        include:
          - name: chromium-linux
            os: ubuntu-latest
            engine: chromium
            cache_browsers: "true"
          - name: webkit-macos
            os: macos-15
            engine: webkit
            cache_browsers: "false"
    runs-on: ${{ matrix.os }}
    steps:
      - uses: actions/checkout@v4

      - uses: actions/setup-node@v4
        with:
          node-version: "22"

      - name: Install dependencies
        run: npm ci

      - name: Setup PlayRight
        uses: karibew/Playright@v0.4.0
        with:
          cache-browsers: ${{ matrix.cache_browsers }}

      - name: Run ${{ matrix.engine }} tests
        env:
          ENGINE: ${{ matrix.engine }}
        run: playright --engine "$ENGINE" test --reporter=github,html

      - name: Upload HTML report on failure
        if: failure()
        uses: actions/upload-artifact@v4
        with:
          name: playright-report-${{ matrix.name }}
          path: playwright-report/
          retention-days: 14
```

---

## Security Notes

- **Zero script injection**: Every action input is passed via `env:` rather than interpolated into `run:` shell strings, and `run` arguments are split into an explicit `argv` array without `eval` or subshell expansion.
- **Strict integrity verification**: `scripts/install-action.sh` downloads `SHA256SUMS` from the GitHub Release and verifies the archive's SHA-256 digest (`sha256sum` on Linux, `shasum -a 256` on macOS) and inspects tar member types and paths (rejecting symlinks, special files, and path traversal) before extracting.
- **No token leakage**: `github-token` is passed to `curl` via stdin (`--config -`), never on the command line.
