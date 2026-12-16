//! Acceptance tests for `locator.allTextContents()`, `locator.allInnerTexts()`, and
//! `locator.innerHTML()` (issue #30) across Chromium and WebKit.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

const PAGE: &str = r##"<!doctype html>
<html>
<head><meta charset="utf-8"><title>Locator Text & HTML</title></head>
<body>
  <ul id="items">
    <li class="item">Alpha <span style="display:none">hidden</span></li>
    <li class="item" style="text-transform:uppercase">beta</li>
    <li class="item"></li>
  </ul>

  <div id="rich"><span class="a">Hello</span> <b>world</b></div>
  <div id="empty"></div>
  <div id="hidden-rich" style="display:none"><em>secret</em></div>

  <svg id="icon"><title>vec</title></svg>

  <div class="dup"><span>one</span></div>
  <div class="dup"><span>two</span></div>

  <div id="stage"></div>
  <button id="btn-appear">Appear</button>

  <iframe id="child" src="/frame"></iframe>

  <script>
    document.getElementById('btn-appear').addEventListener('click', () => {
      setTimeout(() => {
        const el = document.createElement('div');
        el.id = 'delayed-html';
        el.innerHTML = '<i>arrived</i>';
        document.getElementById('stage').appendChild(el);
      }, 100);
    });
  </script>
</body>
</html>"##;

const FRAME_PAGE: &str = r##"<!doctype html>
<html>
<head><meta charset="utf-8"><title>Child Frame</title></head>
<body>
  <p class="f-item">Frame 1<span style="display:none"> hid</span></p>
  <p class="f-item">Frame 2</p>
  <div id="f-rich"><strong>inside</strong></div>
</body>
</html>"##;

fn respond(socket: &mut std::net::TcpStream, status: &str, content_type: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(resp.as_bytes());
}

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
                let raw_path = head.split_whitespace().nth(1).unwrap_or("/");
                let path = raw_path.split('?').next().unwrap_or("/");
                let html = "text/html; charset=utf-8";
                match path {
                    "/" => respond(&mut socket, "200 OK", html, PAGE),
                    "/frame" => respond(&mut socket, "200 OK", html, FRAME_PAGE),
                    "/favicon.ico" => respond(&mut socket, "204 No Content", "image/x-icon", ""),
                    _ => respond(&mut socket, "404 Not Found", "text/plain", "not found"),
                }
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
    fn new(name: &str, base: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("pr-loc30-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let runtime_dir = dir.join("runtime");
        let project_dir = dir.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        let env = Self {
            runtime_dir,
            project_dir,
        };
        let projects: String = engines()
            .iter()
            .map(|e| format!("    {{ name: '{e}', use: {{ engine: '{e}', baseURL: '{base}' }} }},\n"))
            .collect();
        env.write(
            "playright.config.ts",
            &format!(
                "import {{ defineConfig }} from '@crewkit/playright';\n\
                 export default defineConfig({{\n  testDir: './tests',\n  workers: 1,\n  projects: [\n{projects}  ],\n}});\n"
            ),
        );
        env
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.project_dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_playright"));
        cmd.args(args)
            .current_dir(&self.project_dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env("PLAYRIGHT_MAX_HOT_TABS", "4")
            .env("PLAYRIGHT_FREEZE_SECS", "600")
            .env("PLAYRIGHT_HIBERNATE_SECS", "600")
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("PLAYRIGHT_HEADED")
            .env(
                "PLAYRIGHT_TEST_PKG_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test"),
            );
        if let Ok(runtime) = std::env::var("PLAYRIGHT_TEST_JS_RUNTIME") {
            cmd.env("PLAYRIGHT_JS_RUNTIME", runtime);
        }
        cmd.output().expect("failed to execute playright")
    }

    fn test_json(&self, args: &[&str]) -> Value {
        let mut full = vec!["test"];
        full.extend_from_slice(args);
        full.push("--json");
        let out = self.run(&full);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let start = stdout.find("{\n  \"stats\"").unwrap_or_else(|| {
            panic!(
                "no JSON report for {args:?}:\n{stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        serde_json::from_str(&stdout[start..])
            .unwrap_or_else(|e| panic!("bad JSON report for {args:?}: {e}\n{stdout}"))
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

/// The engines this host can run: WebKit exists on macOS only (Linux CI runs Chromium alone).
fn engines() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        &["chromium", "webkit"]
    } else {
        &["chromium"]
    }
}

/// Every title passed on every engine of the host, and nothing else ran.
fn assert_passed_on_all_engines(report: &Value, titles: &[&str]) {
    let tests = report["tests"].as_array().expect("tests array");
    let mut failures = Vec::new();
    for title in titles {
        for &engine in engines() {
            match tests
                .iter()
                .find(|t| t["title"] == *title && t["engine"] == engine)
            {
                None => failures.push(format!("{title} on {engine}: no result")),
                Some(r) if r["status"] != "passed" => failures.push(format!(
                    "{title} on {engine}: {} ({})",
                    r["status"],
                    r["errorMessage"]
                        .as_str()
                        .unwrap_or("")
                        .lines()
                        .take(3)
                        .collect::<Vec<_>>()
                        .join(" | ")
                )),
                Some(_) => {}
            }
        }
    }
    assert!(failures.is_empty(), "FAILED:\n{}", failures.join("\n"));
    assert_eq!(
        tests.len(),
        titles.len() * engines().len(),
        "unexpected test count in {report:#}"
    );
}

const SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

async function expectRejects(promise: Promise<unknown>, pattern?: RegExp): Promise<void> {
  let caught: unknown = undefined;
  try {
    await promise;
  } catch (err) {
    caught = err;
  }
  if (!caught) {
    throw new Error(`expected promise to reject${pattern ? ` matching ${pattern}` : ''}, but it resolved`);
  }
  if (pattern) {
    const msg = caught instanceof Error ? caught.message : String(caught);
    if (!pattern.test(msg)) {
      throw new Error(`expected rejection message matching ${pattern}, got: ${msg}`);
    }
  }
}

test('allTextContents returns textContent of all matches without waiting or strict mode', async ({ page }) => {
  await page.goto('/');

  expect(await page.locator('#items li.item').allTextContents()).toEqual([
    'Alpha hidden',
    'beta',
    '',
  ]);

  // No matches -> returns [] immediately without waiting.
  const t0 = Date.now();
  expect(await page.locator('.does-not-exist').allTextContents()).toEqual([]);
  expect(Date.now() - t0).toBeLessThan(2000);

  // Works inside frames and with filtered locators.
  expect(await page.frameLocator('#child').locator('.f-item').allTextContents()).toEqual([
    'Frame 1 hid',
    'Frame 2',
  ]);
  expect(await page.locator('#items li.item').filter({ hasText: 'Alpha' }).allTextContents()).toEqual([
    'Alpha hidden',
  ]);
});

test('allInnerTexts returns rendered innerText of all matches without waiting or strict mode', async ({ page }) => {
  await page.goto('/');

  // WebKit can include a trailing newline on the first list item. Preserve native innerText.
  const first = await page.evaluate(() => document.querySelector<HTMLElement>('#items li.item')!.innerText);
  expect(first.trim()).toBe('Alpha');
  expect(await page.locator('#items li.item').allInnerTexts()).toEqual([
    first,
    'BETA',
    '',
  ]);

  // No matches -> returns [] immediately without waiting.
  const t0 = Date.now();
  expect(await page.locator('.does-not-exist').allInnerTexts()).toEqual([]);
  expect(Date.now() - t0).toBeLessThan(2000);

  // Non-HTMLElement (SVG) falls back to empty string rather than null/undefined.
  expect(await page.locator('#icon').allInnerTexts()).toEqual(['']);

  // The same native line-break behavior applies inside frames.
  const frameFirst = await page.evaluate(() =>
    document.querySelector<HTMLIFrameElement>('#child')!.contentDocument!.querySelector<HTMLElement>('.f-item')!.innerText
  );
  expect(frameFirst.trim()).toBe('Frame 1');
  expect(await page.frameLocator('#child').locator('.f-item').allInnerTexts()).toEqual([
    frameFirst,
    'Frame 2',
  ]);
});

test('innerHTML returns markup, waits for attachment, and enforces strict mode and timeout', async ({ page }) => {
  await page.goto('/');

  expect(await page.locator('#rich').innerHTML()).toBe('<span class="a">Hello</span> <b>world</b>');
  expect(await page.locator('#empty').innerHTML()).toBe('');
  // Hidden but attached element resolves immediately (waits for attachment, not visibility).
  expect(await page.locator('#hidden-rich').innerHTML()).toBe('<em>secret</em>');

  // Works inside frames.
  expect(await page.frameLocator('#child').locator('#f-rich').innerHTML()).toBe('<strong>inside</strong>');

  // Waits for delayed attachment.
  await page.locator('#btn-appear').click();
  expect(await page.locator('#delayed-html').innerHTML({ timeout: 2000 })).toBe('<i>arrived</i>');

  // Missing element rejects after timeout.
  await expectRejects(page.locator('#never-exists').innerHTML({ timeout: 150 }));

  // Multiple matches reject with strict mode violation.
  await expectRejects(
    page.locator('.dup').innerHTML({ timeout: 150 }),
    /strict mode violation/i
  );
});
"#;

#[test]
fn test_locator_text_and_html_methods() {
    let base = start_server();
    let env = RunnerEnv::new("text-html", &base);
    env.write("tests/locator-text-html.spec.ts", SPEC);
    let report = env.test_json(&["tests/locator-text-html.spec.ts"]);
    assert_passed_on_all_engines(
        &report,
        &[
            "allTextContents returns textContent of all matches without waiting or strict mode",
            "allInnerTexts returns rendered innerText of all matches without waiting or strict mode",
            "innerHTML returns markup, waits for attachment, and enforces strict mode and timeout",
        ],
    );
}
