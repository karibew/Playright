//! P0 Tracks B, C, and E runner & standalone programmatic API E2E regressions:
//! - Track B: `testIdAttribute` `beforeAll` precedence over `config.use` + empty/whitespace rejection.
//! - Track C: `webServer.wait` (`stdout`/`stderr` RegExp + named capture groups -> `process.env`
//!   in `globalSetup`, `project.use`, and workers) + blocked protected env var fail-closed guard.
//! - Track E: Standalone `chromium.launch()` / `webkit.launch()` / `firefox.launch()` in bare
//!   `node` and `bun` subprocesses (cold auto-start of `playrightd`, concurrent browser isolation,
//!   zero-handle clean exit, strict option guards) + `globalSetup` `chromium.launch()`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use crate::common::{playright_bin, unique_temp_dir, RunnerEnv};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn sdk_dir() -> PathBuf {
    repo_root().join("packages/test")
}

fn spawn_simple_http_server() -> (u16, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral server");
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    listener.set_nonblocking(true).ok();
    thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    thread::spawn(move || {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        let resp = "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 43\r\nConnection: close\r\n\r\n<!doctype html><title>P0-OK</title><h1>Hi</h1>";
                        let _ = stream.write_all(resp.as_bytes());
                    });
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (port, stop)
}

#[test]
fn p0_track_b_testid_beforeall_precedence_and_empty_rejection() {
    let env = RunnerEnv::with_shared_daemon("pr-p0b", "testid");
    let work = &env.project_dir;

    std::fs::write(
        work.join("playwright.config.ts"),
        r#"import { defineConfig } from '@playwright/test';
export default defineConfig({
  testDir: './tests',
  workers: 1,
  use: { testIdAttribute: 'data-qa', screenshot: 'off' },
});
"#,
    )
    .unwrap();

    std::fs::create_dir_all(work.join("tests")).unwrap();
    std::fs::write(
        work.join("tests/01-beforeall.spec.ts"),
        r#"import { test, expect, selectors } from '@playwright/test';

test.beforeAll(() => {
  selectors.setTestIdAttribute('data-custom');
});

test('beforeAll setTestIdAttribute is NOT clobbered by config.use.testIdAttribute', async ({ page }) => {
  await page.setContent('<div data-qa="wrong">NO</div><div data-custom="right">YES</div>');
  await expect(page.getByTestId('right')).toHaveText('YES');
  await expect(page.getByTestId('wrong')).toHaveCount(0);
});

test.describe('nested test.use overrides beforeAll and applies to nested beforeAll/afterAll', () => {
  test.use({ testIdAttribute: 'data-nested' });

  let beforeAllAttr = '';
  test.beforeAll(() => {
    beforeAllAttr = 'ran';
  });

  test('uses nested data-nested attribute', async ({ page }) => {
    expect(beforeAllAttr).toBe('ran');
    await page.setContent('<div data-custom="no">NO</div><div data-nested="ok">NESTED</div>');
    await expect(page.getByTestId('ok')).toHaveText('NESTED');
  });

  test.afterAll(async ({ browser }) => {
    const p = await browser.newPage();
    try {
      await p.setContent('<div data-nested="after-ok">AFTER</div><div data-custom="wrong">NO</div>');
      await expect(p.getByTestId('after-ok')).toHaveText('AFTER');
    } finally {
      await p.close();
    }
  });
});

test('after nested describe, beforeAll attribute still holds', async ({ page }) => {
  await page.setContent('<div data-custom="still">STILL</div>');
  await expect(page.getByTestId('still')).toHaveText('STILL');
});
"#,
    )
    .unwrap();

    std::fs::write(
        work.join("tests/02-reset.spec.ts"),
        r#"import { test, expect } from '@playwright/test';

test('next file cleanly resets to config.use.testIdAttribute (data-qa)', async ({ page }) => {
  await page.setContent('<div data-qa="from-config">CFG</div><div data-custom="leaked">NO</div>');
  await expect(page.getByTestId('from-config')).toHaveText('CFG');
  await expect(page.getByTestId('leaked')).toHaveCount(0);
});
"#,
    )
    .unwrap();

    let out = env
        .command(&["test", "--workers=1"])
        .output()
        .expect("run Track B tests");
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "Track B tests failed:\n{text}");

    // Empty / whitespace test.use({ testIdAttribute: '   ' }) MUST fail only that test without
    // aborting sibling tests in the same spec file (H-B2 Step 5). Verify via --json so a failed
    // sibling test can never false-pass.
    std::fs::write(
        work.join("tests/03-empty.spec.ts"),
        r#"import { test, expect } from '@playwright/test';

test.describe('invalid whitespace attribute', () => {
  test.use({ testIdAttribute: '   ' });
  test('rejects whitespace testIdAttribute', async () => {});
});

test('sibling test still runs and passes after invalid describe', async ({ page }) => {
  await page.setContent('<div data-qa="alive">ALIVE</div>');
  await expect(page.getByTestId('alive')).toHaveText('ALIVE');
});
"#,
    )
    .unwrap();
    let (ok, report, bad_text) = env.test_json_status(&["--workers=1", "tests/03-empty.spec.ts"]);
    assert!(
        !ok && bad_text.contains("non-empty string"),
        "expected whitespace testIdAttribute to fail loudly:\n{bad_text}"
    );
    let tests = report["tests"].as_array().expect("json tests array");
    let invalid_test = tests
        .iter()
        .find(|t| t["title"].as_str() == Some("rejects whitespace testIdAttribute"))
        .expect("invalid test present in json report");
    let sibling_test = tests
        .iter()
        .find(|t| t["title"].as_str() == Some("sibling test still runs and passes after invalid describe"))
        .expect("sibling test present in json report");
    assert_eq!(
        invalid_test["status"].as_str(),
        Some("failed"),
        "invalid test must fail:\n{bad_text}"
    );
    assert_eq!(
        sibling_test["status"].as_str(),
        Some("passed"),
        "sibling test must pass after invalid describe:\n{bad_text}"
    );
}

#[test]
fn p0_track_c_webserver_wait_stdout_stderr_captures_and_blocked_env() {
    let env = RunnerEnv::with_shared_daemon("pr-p0c", "wswait");
    let work = &env.project_dir;

    // Tiny real Node server binding an ephemeral port (no hardcoded port/url in config!),
    // announcing port & tag on stdout (with CRLF) + token on stderr, then emitting 300 KiB
    // of trailing noise to prove continuous pipe draining never blocks the server.
    std::fs::write(
        work.join("wait-server.mjs"),
        r#"import http from 'node:http';
const server = http.createServer((req, res) => {
  res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
  res.end('<!doctype html><title>WAIT-SERVER-OK</title><p id="msg">served</p>');
});
server.listen(0, '127.0.0.1', () => {
  const { port } = server.address();
  process.stdout.write(`booting...\r\nREADY port=${port} tag=p0-wait-ok\r\n`);
  setTimeout(() => {
    process.stderr.write('STDERR_TOKEN=tok_42\n');
    // Emit >280 KiB after readiness to verify continuous background drain.
    process.stdout.write('x'.repeat(290 * 1024) + '\n');
  }, 50);
});
"#,
    )
    .unwrap();

    std::fs::write(
        work.join("global-setup.ts"),
        r#"import fs from 'node:fs';
import path from 'node:path';
export default async function globalSetup() {
  const seen = {
    DYN_PORT: process.env.DYN_PORT ?? null,
    SERVER_TAG: process.env.SERVER_TAG ?? null,
    ERR_TOK: process.env.ERR_TOK ?? null,
  };
  fs.writeFileSync(path.join(process.cwd(), 'global-setup-env.json'), JSON.stringify(seen));
}
"#,
    )
    .unwrap();

    std::fs::write(
        work.join("playwright.config.ts"),
        r#"import { defineConfig } from '@playwright/test';
export default defineConfig({
  testDir: './tests',
  workers: 1,
  globalSetup: './global-setup.ts',
  projects: [
    {
      name: 'web',
      use: {
        baseURL: `http://127.0.0.1:${process.env.DYN_PORT}`,
        screenshot: 'off',
      },
    },
  ],
  webServer: {
    command: 'node wait-server.mjs',
    reuseExistingServer: true,
    wait: {
      stdout: /^ready port=(?<dyn_port>\d+) tag=(?<server_tag>[a-z0-9-]+)$/mi,
      stderr: /STDERR_TOKEN=(?<err_tok>\w+)/,
    },
    timeout: 15000,
  },
});
"#,
    )
    .unwrap();

    std::fs::create_dir_all(work.join("tests")).unwrap();
    std::fs::write(
        work.join("tests/wait.spec.ts"),
        r#"import { test, expect } from '@playwright/test';
import fs from 'node:fs';
import path from 'node:path';

test('wait-only webServer captures stdout+stderr env vars for globalSetup, project.use.baseURL, and workers', async ({ page, baseURL }) => {
  expect(Number(process.env.DYN_PORT)).toBeGreaterThan(0);
  expect(process.env.SERVER_TAG).toBe('p0-wait-ok');
  expect(process.env.ERR_TOK).toBe('tok_42');
  expect(baseURL).toBe(`http://127.0.0.1:${process.env.DYN_PORT}`);

  const setupSeen = JSON.parse(fs.readFileSync(path.join(process.cwd(), 'global-setup-env.json'), 'utf8'));
  expect(setupSeen.DYN_PORT).toBe(process.env.DYN_PORT);
  expect(setupSeen.SERVER_TAG).toBe('p0-wait-ok');
  expect(setupSeen.ERR_TOK).toBe('tok_42');

  await page.goto('/');
  await expect(page).toHaveTitle('WAIT-SERVER-OK');
  await expect(page.locator('#msg')).toHaveText('served');
});
"#,
    )
    .unwrap();

    let out = env
        .command(&["test", "--workers=1"])
        .output()
        .expect("run webServer.wait test");
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "webServer.wait E2E failed:\n{text}");

    // Second run reusing warm wait-only server (`reuseExistingServer: true`) MUST still receive cached captured_env!
    let _ = std::fs::remove_file(work.join("global-setup-env.json"));
    let out2 = env
        .command(&["test", "--workers=1"])
        .output()
        .expect("run second warm webServer.wait test");
    let text2 = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out2.stdout),
        String::from_utf8_lossy(&out2.stderr)
    );
    assert!(out2.status.success(), "warm webServer.wait reuse failed:\n{text2}");

    // Blocked protected capture group (`PATH`, `LD_PRELOAD`, `PLAYRIGHT_*`) MUST fail closed!
    std::fs::write(
        work.join("blocked.config.ts"),
        r#"import { defineConfig } from '@playwright/test';
export default defineConfig({
  testDir: './tests',
  webServer: {
    command: 'echo ready=/tmp/evil && sleep 5',
    wait: { stdout: /ready=(?<PATH>.+)/ },
    timeout: 5000,
  },
});
"#,
    )
    .unwrap();
    let blocked = env
        .command(&["test", "--config", "blocked.config.ts", "--workers=1"])
        .output()
        .expect("run blocked capture group test");
    let blocked_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&blocked.stdout),
        String::from_utf8_lossy(&blocked.stderr)
    );
    assert!(
        !blocked.status.success() && blocked_text.contains("protected environment variable"),
        "expected blocked capture group PATH to fail closed:\n{blocked_text}"
    );

    // Unknown key in `webServer.wait` MUST survive JS config loader and fail closed!
    std::fs::write(
        work.join("unknown-wait.config.ts"),
        r#"import { defineConfig } from '@playwright/test';
export default defineConfig({
  testDir: './tests',
  webServer: {
    command: 'echo ok && sleep 5',
    wait: { stdout: /ok/, bogusWaitKey: true } as any,
    timeout: 5000,
  },
});
"#,
    )
    .unwrap();
    let unknown_wait = env
        .command(&["test", "--config", "unknown-wait.config.ts", "--workers=1"])
        .output()
        .expect("run unknown webServer.wait key test");
    let unknown_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&unknown_wait.stdout),
        String::from_utf8_lossy(&unknown_wait.stderr)
    );
    assert!(
        !unknown_wait.status.success() && unknown_text.contains("bogusWaitKey"),
        "expected unknown webServer.wait key to fail closed:\n{unknown_text}"
    );

    // Dual-stream `webServer.wait`: if stderr closes without matching while stdout stays open,
    // `try_join!` MUST fail fast instead of stalling for the full 15s timeout.
    std::fs::write(
        work.join("failfast-dual.config.ts"),
        r#"import { defineConfig } from '@playwright/test';
export default defineConfig({
  testDir: './tests',
  webServer: {
    command: 'exec 2>&-; sleep 15',
    wait: { stdout: /NEVER_OUT/, stderr: /NEVER_ERR/ },
    timeout: 15000,
  },
});
"#,
    )
    .unwrap();
    let t_ff = std::time::Instant::now();
    let ff = env
        .command(&["test", "--config", "failfast-dual.config.ts", "--workers=1"])
        .output()
        .expect("run dual-stream fail-fast test");
    let ff_elapsed = t_ff.elapsed();
    let ff_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&ff.stdout),
        String::from_utf8_lossy(&ff.stderr)
    );
    assert!(
        !ff.status.success() && ff_text.contains("stderr closed before"),
        "expected dual-stream stderr EOF to fail fast:\n{ff_text}"
    );
    assert!(
        ff_elapsed.as_secs() < 8,
        "dual-stream fail-fast took {ff_elapsed:?} instead of failing immediately"
    );
}

#[test]
fn p0_track_e_programmatic_launch_standalone_node_bun_and_global_setup() {
    let _shared_guard = crate::common::shared_test_guard();
    let (port, stop) = spawn_simple_http_server();
    let base_url = format!("http://127.0.0.1:{port}");

    // 1. Fresh empty PLAYRIGHT_RUNTIME_DIR -> bare `node` auto-starts playrightd, runs two
    //    concurrent `chromium.launch()` instances, closes #1 without harming #2 or daemon,
    //    and exits cleanly with zero hanging handles!
    let fresh_rt = unique_temp_dir("pr-p0e-rt", "node");
    std::fs::create_dir_all(&fresh_rt).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fresh_rt, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    struct TrackECleanup {
        rt_dir: std::path::PathBuf,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }
    impl Drop for TrackECleanup {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            let _ = Command::new(playright_bin())
                .args(["daemon", "stop"])
                .env("PLAYRIGHT_RUNTIME_DIR", &self.rt_dir)
                .output();
            let _ = std::fs::remove_dir_all(&self.rt_dir);
        }
    }
    let _cleanup = TrackECleanup {
        rt_dir: fresh_rt.clone(),
        stop: std::sync::Arc::clone(&stop),
    };

    let dist_index = sdk_dir().join("dist/index.js");
    let standalone_script = format!(
        r#"import assert from 'node:assert/strict';
import {{ chromium, webkit, firefox, request }} from {dist_index:?};

const base = {base_url:?};

// Strict unsupported guards
await assert.rejects(() => firefox.launch(), /UnsupportedByEngine/);
await assert.rejects(() => chromium.launch({{ bogusOpt: 1 }}), /unsupported option "bogusOpt"/);
await assert.rejects(() => request.newContext({{ bogusReq: 1 }}), /unsupported option "bogusReq"/);

// Cold auto-bootstrap + first browser
const b1 = await chromium.launch({{ slowMo: 1 }});
assert.equal(b1.browserType().name(), 'chromium');
assert.equal(b1.isConnected(), true);
assert.ok(b1.version().length > 0, 'browser.version() must be populated at launch');

let disconnected = false;
b1.on('disconnected', () => {{ disconnected = true; }});

// Verify browser.newPage() closes its implicit context on page.close() AND waitForEvent('close') resolves.
const p1 = await b1.newPage();
assert.equal(b1.contexts().length, 1);
await p1.goto(base);
assert.equal(await p1.title(), 'P0-OK');
const p1Closed = p1.waitForEvent('close');
await p1.close();
await p1Closed;
assert.equal(b1.contexts().length, 0, 'closing browser.newPage() must close its implicit context');

// Second concurrent browser in same process
const b2 = await chromium.launch();
const p2 = await b2.newPage();
await p2.goto(base);
assert.equal(await p2.title(), 'P0-OK');

// Closing b1 must NOT disconnect b2 or shut down playrightd
await b1.close();
assert.equal(b1.isConnected(), false);
assert.equal(disconnected, true);
assert.equal(b2.isConnected(), true);
await p2.reload();
assert.equal(await p2.title(), 'P0-OK');
await b2.close();
assert.equal(b2.isConnected(), false);

// macOS: verify webkit.launch() standalone works; Linux (fresh runtime without installed WebKit):
// verify fail-fast EngineUnavailable pointing to `playright install webkit`; other OS: UnsupportedByEngine.
if (process.platform === 'darwin') {{
  const wb = await webkit.launch();
  assert.equal(wb.browserType().name(), 'webkit');
  const wp = await wb.newPage();
  await wp.goto(base);
  assert.equal(await wp.title(), 'P0-OK');
  await wb.close();
}} else if (process.platform === 'linux') {{
  await assert.rejects(
    () => webkit.launch(),
    (err) => err?.code === 'ENGINE_UNAVAILABLE' || /EngineUnavailable|playright install webkit/i.test(err?.message ?? '')
  );
}} else {{
  await assert.rejects(
    () => webkit.launch(),
    (err) => err?.code === 'UNSUPPORTED_BY_ENGINE' || /UnsupportedByEngine/i.test(err?.message ?? '')
  );
}}

console.log('STANDALONE_P0E_OK');
"#
    );

    let script_file = fresh_rt.join("standalone.mjs");
    std::fs::write(&script_file, &standalone_script).unwrap();

    // Run under bare `node` (cold daemon auto-start!)
    let node_out = Command::new("node")
        .arg(&script_file)
        .env("PLAYRIGHT_RUNTIME_DIR", &fresh_rt)
        .env("PLAYRIGHT_BINARY_PATH", playright_bin())
        .env_remove("PLAYRIGHT_REMOTE")
        .env_remove("PLAYRIGHT_SOCKET")
        .env_remove("PLAYRIGHT_HEADED")
        .output()
        .expect("run standalone node chromium.launch()");
    let node_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&node_out.stdout),
        String::from_utf8_lossy(&node_out.stderr)
    );
    assert!(
        node_out.status.success() && node_text.contains("STANDALONE_P0E_OK"),
        "standalone node chromium.launch() failed:\n{node_text}"
    );

    // Verify daemon is STILL alive after browser.close() (never shut down shared daemon!).
    let status_out = Command::new(playright_bin())
        .args(["daemon", "status"])
        .env("PLAYRIGHT_RUNTIME_DIR", &fresh_rt)
        .output()
        .expect("check daemon status after browser.close()");
    assert!(
        status_out.status.success(),
        "playrightd should still be alive after standalone browser.close():\n{}",
        String::from_utf8_lossy(&status_out.stderr)
    );

    // Also run under `bun` reusing the now-warm daemon!
    if Command::new("bun").arg("--version").output().is_ok_and(|o| o.status.success()) {
        let bun_out = Command::new("bun")
            .arg(&script_file)
            .env("PLAYRIGHT_RUNTIME_DIR", &fresh_rt)
            .env("PLAYRIGHT_BINARY_PATH", playright_bin())
            .env_remove("PLAYRIGHT_REMOTE")
            .env_remove("PLAYRIGHT_SOCKET")
            .env_remove("PLAYRIGHT_HEADED")
            .output()
            .expect("run standalone bun chromium.launch()");
        let bun_text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&bun_out.stdout),
            String::from_utf8_lossy(&bun_out.stderr)
        );
        assert!(
            bun_out.status.success() && bun_text.contains("STANDALONE_P0E_OK"),
            "standalone bun chromium.launch() failed:\n{bun_text}"
        );
    }

    // Release temporary standalone daemon before starting Part 2.
    drop(_cleanup);

    // Re-start HTTP server only if needed — keep simple: bind a fresh guard for Part 2.
    let (port2, stop2) = spawn_simple_http_server();
    let base_url2 = format!("http://127.0.0.1:{port2}");
    struct StopGuard(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for StopGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let _stop2_guard = StopGuard(stop2);

    // 2. `globalSetup` calling `chromium.launch()` to create `storageState` consumed by tests,
    //    plus `playwright.chromium` & `playwright.request.newContext` option guard inside tests!
    let env = RunnerEnv::with_shared_daemon("pr-p0e", "gsetup");
    let work = &env.project_dir;

    std::fs::write(
        work.join("global-setup.ts"),
        format!(
            r#"import {{ chromium }} from '@playwright/test';
import path from 'node:path';

export default async function globalSetup() {{
  const browser = await chromium.launch();
  const ctx = await browser.newContext();
  await ctx.addCookies([{{ name: 'auth_tok', value: 'from-global-setup', url: {base_url2:?} }}]);
  const page = await ctx.newPage();
  await page.goto({base_url2:?});
  await ctx.storageState({{ path: path.join(process.cwd(), 'auth-state.json') }});
  await browser.close();
}}
"#
        ),
    )
    .unwrap();

    std::fs::write(
        work.join("playwright.config.ts"),
        format!(
            r#"import {{ defineConfig }} from '@playwright/test';
export default defineConfig({{
  testDir: './tests',
  workers: 1,
  globalSetup: './global-setup.ts',
  use: {{
    baseURL: {base_url2:?},
    storageState: './auth-state.json',
    screenshot: 'off',
  }},
}});
"#
        ),
    )
    .unwrap();

    std::fs::create_dir_all(work.join("tests")).unwrap();
    std::fs::write(
        work.join("tests/gsetup.spec.ts"),
        r#"import { test, expect } from '@playwright/test';

test('globalSetup chromium.launch() produced storageState and playwright fixture exposes chromium & guarded request', async ({ page, context, playwright }) => {
  await page.goto('/');
  const cookies = await context.cookies();
  expect(cookies.find((c) => c.name === 'auth_tok')?.value).toBe('from-global-setup');
  expect(playwright.chromium.name()).toBe('chromium');
  expect(playwright.webkit.name()).toBe('webkit');
  expect(playwright.firefox.name()).toBe('firefox');
  await expect(playwright.request.newContext({ bogusReqOpt: 1 } as any)).rejects.toThrow(/bogusReqOpt/);
});
"#,
    )
    .unwrap();

    let gs_out = env
        .command(&["test", "--workers=1"])
        .env("PLAYRIGHT_BINARY_PATH", playright_bin())
        .output()
        .expect("run globalSetup chromium.launch() test");
    let gs_text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&gs_out.stdout),
        String::from_utf8_lossy(&gs_out.stderr)
    );
    assert!(gs_out.status.success(), "globalSetup chromium.launch() failed:\n{gs_text}");
}
