//! Browser launch & CDP/tracing APIs (issue #56):
//! - `browser.newBrowserCDPSession()` (`Browser.getVersion`, `on`/`off`/`detach`, WebKit `UnsupportedByEngine`)
//! - `browser.startTracing(page?, options?)` / `browser.stopTracing()` (Buffer + `options.path`, WebKit `UnsupportedByEngine`)
//! - `use.launchOptions` (`slowMo` per-action on shared daemon, launch-time mismatch warning)
//! - `use.channel` resolution & clear error on unknown/missing channels

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use playright_cdp::launcher::{
    managed_browser_dir, MANAGED_BROWSER_BIN, PINNED_CHROME_HEADLESS_SHELL_VERSION,
};
use playright_cdp::resolve_channel_binary;
use playright_protocol::ErrorCode;
use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

fn start_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { continue };
            std::thread::spawn(move || {
                let mut data = Vec::new();
                let mut buf = [0u8; 8192];
                loop {
                    let Ok(n) = socket.read(&mut buf) else { return };
                    if n == 0 {
                        return;
                    }
                    data.extend_from_slice(&buf[..n]);
                    if data.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&data).to_string();
                let path = head
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .split('?')
                    .next()
                    .unwrap_or("/")
                    .to_string();
                let (status, ctype, body) = match path.as_str() {
                    "/plain" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "<!doctype html><title>launch-apis</title><button id='btn' onclick='window.__clicks=(window.__clicks||0)+1'>Click</button>",
                    ),
                    "/favicon.ico" => ("204 No Content", "image/x-icon", ""),
                    _ => ("404 Not Found", "text/plain", "not found"),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes());
            });
        }
    });
    format!("http://{addr}")
}

struct RunnerEnv {
    runtime_dir: PathBuf,
    project_dir: PathBuf,
}

impl RunnerEnv {
    fn new(name: &str, config_src: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("pr-launch56-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let runtime_dir = dir.join("runtime");
        let project_dir = dir.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        let env = Self {
            runtime_dir,
            project_dir,
        };
        env.write("playright.config.ts", config_src);
        env
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.project_dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn command(&self, args: &[&str]) -> StdCommand {
        let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_playright"));
        cmd.args(args)
            .current_dir(&self.project_dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env("PLAYRIGHT_MAX_HOT_TABS", "6")
            .env("PLAYRIGHT_FREEZE_SECS", "600")
            .env("PLAYRIGHT_HIBERNATE_SECS", "600")
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("PLAYRIGHT_HEADED")
            .env_remove("PLAYRIGHT_CHROME_CHANNEL")
            .env_remove("PLAYRIGHT_LAUNCH_OPTIONS_JSON")
            .env(
                "PLAYRIGHT_TEST_PKG_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test"),
            );
        if let Ok(runtime) = std::env::var("PLAYRIGHT_TEST_JS_RUNTIME") {
            cmd.env("PLAYRIGHT_JS_RUNTIME", runtime);
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args)
            .output()
            .expect("failed to execute playright")
    }

    fn test_json(&self, args: &[&str]) -> (Value, String) {
        let mut full = vec!["test"];
        full.extend_from_slice(args);
        full.push("--json");
        let out = self.run(&full);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        let start = stdout.find("{\n  \"stats\"").unwrap_or_else(|| {
            panic!("no JSON report for {args:?}:\n{stdout}{stderr}");
        });
        let report = serde_json::from_str(&stdout[start..])
            .unwrap_or_else(|e| panic!("bad JSON report for {args:?}: {e}\n{stdout}"));
        (report, stderr)
    }
}

impl Drop for RunnerEnv {
    fn drop(&mut self) {
        let _ = self.run(&["daemon", "stop"]);
        if let Some(parent) = self.runtime_dir.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

const PROJECTS: &[&str] = if cfg!(target_os = "macos") {
    &["chromium", "webkit"]
} else {
    &["chromium"]
};

fn multi_engine_config(base: &str) -> String {
    let projects: String = PROJECTS
        .iter()
        .map(|p| format!("    {{ name: '{p}', use: {{ engine: '{p}' }} }},\n"))
        .collect();
    format!(
        "import {{ defineConfig }} from '@crewkit/playright';\n\
         export default defineConfig({{\n  testDir: './tests',\n  workers: 1,\n  \
         use: {{ baseURL: '{base}' }},\n  projects: [\n{projects}  ],\n}});\n"
    )
}

fn assert_all_passed(report: &Value, titles: &[&str], engines: &[&str]) {
    let tests = report["tests"].as_array().expect("tests array");
    for title in titles {
        for engine in engines {
            let r = tests
                .iter()
                .find(|t| t["title"] == *title && t["engine"] == *engine)
                .unwrap_or_else(|| {
                    panic!("no result titled {title:?} on {engine} in {report:#}")
                });
            assert_eq!(r["status"], "passed", "{title} on {engine}: {r:#}");
        }
    }
    assert_eq!(
        tests.len(),
        titles.len() * engines.len(),
        "unexpected test count in {report:#}"
    );
}

const BROWSER_CDP_AND_TRACING_SPEC: &str = r#"import fs from 'node:fs/promises';
import path from 'node:path';
import { test, expect } from '@crewkit/playright';

test('browser.newBrowserCDPSession supports Browser.getVersion and rejects on WebKit', async ({ browser, browserName }) => {
  if (browserName !== 'chromium') {
    let err: any = null;
    try {
      await browser.newBrowserCDPSession();
    } catch (e) {
      err = e;
    }
    expect(err).not.toBeNull();
    expect(err.code).toBe('UNSUPPORTED_BY_ENGINE');
    return;
  }

  const cdp = await browser.newBrowserCDPSession();
  const version = await cdp.send('Browser.getVersion');
  expect(typeof version.product).toBe('string');
  expect(version.product.length).toBeGreaterThan(0);
  expect(typeof version.protocolVersion).toBe('string');

  const events: unknown[] = [];
  const onTarget = (ev: unknown) => events.push(ev);
  cdp.on('Target.targetCreated', onTarget);
  cdp.off('Target.targetCreated', onTarget);

  await cdp.detach();
  let detachedErr = '';
  try {
    await cdp.send('Browser.getVersion');
  } catch (e) {
    detachedErr = String((e as Error).message);
  }
  expect(detachedErr).toMatch(/detached/i);
});

test('browser.startTracing and stopTracing capture JSON trace and reject on WebKit', async ({ browser, page, browserName }, testInfo) => {
  if (browserName !== 'chromium') {
    let err: any = null;
    try {
      await browser.startTracing(page);
    } catch (e) {
      err = e;
    }
    expect(err).not.toBeNull();
    expect(err.code).toBe('UNSUPPORTED_BY_ENGINE');
    return;
  }

  const tracePath = path.join(testInfo.outputDir, 'browser-trace.json');
  await browser.startTracing(page, { screenshots: true, path: tracePath });
  await page.goto('/plain');
  await page.locator('#btn').click();
  const buf = await browser.stopTracing();

  expect(Buffer.isBuffer(buf)).toBe(true);
  expect(buf.length).toBeGreaterThan(20);
  const parsed = JSON.parse(buf.toString('utf8'));
  expect(Array.isArray(parsed.traceEvents)).toBe(true);
  expect(parsed.traceEvents.length).toBeGreaterThan(0);

  const onDisk = await fs.readFile(tracePath);
  expect(onDisk.equals(buf)).toBe(true);
});
"#;

#[test]
fn test_browser_cdp_session_and_tracing() {
    let base = start_server();
    let env = RunnerEnv::new("cdp-trace", &multi_engine_config(&base));
    env.write("tests/browser_cdp.spec.ts", BROWSER_CDP_AND_TRACING_SPEC);
    let (report, _) = env.test_json(&["tests/browser_cdp.spec.ts"]);
    assert_all_passed(
        &report,
        &[
            "browser.newBrowserCDPSession supports Browser.getVersion and rejects on WebKit",
            "browser.startTracing and stopTracing capture JSON trace and reject on WebKit",
        ],
        PROJECTS,
    );
}

#[test]
fn test_use_launch_options_slow_mo() {
    let base = start_server();
    let cfg = format!(
        "import {{ defineConfig }} from '@crewkit/playright';\n\
         export default defineConfig({{\n  testDir: './tests',\n  workers: 1,\n  \
         use: {{ baseURL: '{base}', engine: 'chromium', launchOptions: {{ slowMo: 120 }} }},\n}});\n"
    );
    let env = RunnerEnv::new("slowmo", &cfg);
    env.write(
        "tests/slowmo.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test('launchOptions.slowMo delays actions per-context', async ({ page }) => {
  const started = Date.now();
  await page.goto('/plain');
  await page.locator('#btn').click();
  await page.locator('#btn').click();
  const elapsed = Date.now() - started;
  expect(elapsed).toBeGreaterThanOrEqual(250);
  const clicks = await page.evaluate(() => (window as any).__clicks);
  expect(clicks).toBe(2);
});
"#,
    );
    let (report, stderr) = env.test_json(&["tests/slowmo.spec.ts"]);
    assert_all_passed(
        &report,
        &["launchOptions.slowMo delays actions per-context"],
        &["chromium"],
    );
    assert!(
        !stderr.contains("different launch options"),
        "slowMo alone should not emit a shared-daemon mismatch warning: {stderr}"
    );
}

#[test]
fn test_shared_daemon_launch_options_mismatch_warns_without_crashing() {
    let base = start_server();
    let base_cfg = format!(
        "import {{ defineConfig }} from '@crewkit/playright';\n\
         export default defineConfig({{\n  testDir: './tests',\n  workers: 1,\n  \
         use: {{ baseURL: '{base}', engine: 'chromium' }},\n}});\n"
    );
    let env = RunnerEnv::new("mismatch", &base_cfg);
    env.write(
        "tests/ok.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';
test('still runs on shared daemon', async ({ page }) => {
  await page.goto('/plain');
  await expect(page).toHaveTitle('launch-apis');
});
"#,
    );

    // Boot shared daemon with default launch options.
    let (first_report, _) = env.test_json(&["tests/ok.spec.ts"]);
    assert_all_passed(
        &first_report,
        &["still runs on shared daemon"],
        &["chromium"],
    );

    // Now run with a different launch-time-only option against the already-running daemon.
    let mismatch_cfg = format!(
        "import {{ defineConfig }} from '@crewkit/playright';\n\
         export default defineConfig({{\n  testDir: './tests',\n  workers: 1,\n  \
         use: {{ baseURL: '{base}', engine: 'chromium', launchOptions: {{ args: ['--window-size=1024,768'] }} }},\n}});\n"
    );
    env.write("playright.config.ts", &mismatch_cfg);
    let (second_report, stderr) = env.test_json(&["tests/ok.spec.ts"]);
    assert_all_passed(
        &second_report,
        &["still runs on shared daemon"],
        &["chromium"],
    );
    assert!(
        stderr.contains("shared playrightd is already running with different launch options")
            && stderr.contains("args"),
        "expected mismatch warning mentioning args on stderr, got: {stderr}"
    );
}

#[test]
fn test_use_channel_resolution_and_invalid_channel_error() {
    // Unit-level verification of channel resolution.
    let base_dir = std::env::temp_dir().join(format!("pr-chan-it-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base_dir);
    let managed_dir = managed_browser_dir(
        &base_dir.join("browsers"),
        PINNED_CHROME_HEADLESS_SHELL_VERSION,
    );
    std::fs::create_dir_all(&managed_dir).unwrap();
    let bin = managed_dir.join(MANAGED_BROWSER_BIN);
    std::fs::write(&bin, b"#!/bin/sh\n").unwrap();

    let resolved = resolve_channel_binary(&base_dir, "chromium-headless-shell", true).unwrap();
    assert_eq!(resolved, bin);

    let err = resolve_channel_binary(&base_dir, "not-a-real-channel", true).unwrap_err();
    assert_eq!(err.code(), ErrorCode::InvalidRequest);
    assert!(err.to_string().contains("unsupported browser channel"));

    let _ = std::fs::remove_dir_all(&base_dir);

    // End-to-end CLI verification: invalid channel produces a clear error.
    let server = start_server();
    let bad_cfg = format!(
        "import {{ defineConfig }} from '@crewkit/playright';\n\
         export default defineConfig({{\n  testDir: './tests',\n  workers: 1,\n  \
         use: {{ baseURL: '{server}', engine: 'chromium', channel: 'not-a-real-channel' }},\n}});\n"
    );
    let env = RunnerEnv::new("bad-channel", &bad_cfg);
    env.write(
        "tests/noop.spec.ts",
        "import { test } from '@crewkit/playright'; test('noop', async () => {});\n",
    );
    let out = env.run(&["test", "tests/noop.spec.ts"]);
    assert!(!out.status.success(), "expected failure for invalid channel");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unsupported browser channel"),
        "expected clear channel error in stderr, got: {stderr}"
    );
}
