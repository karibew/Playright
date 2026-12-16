//! Issue #31: `locator.blur()`, `locator.tap()`, `locator.selectText()`, and `locator.highlight()`.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

#[cfg(target_os = "macos")]
const PROJECTS: &[&str] = &["chromium", "webkit"];
#[cfg(not(target_os = "macos"))]
const PROJECTS: &[&str] = &["chromium"];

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
                let req_line = head.split("\r\n").next().unwrap_or("");
                let path = req_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .split('?')
                    .next()
                    .unwrap_or("/")
                    .to_string();

                let (status, ctype, body) = match path.as_str() {
                    "/ops" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        r#"<!doctype html>
<html>
<head><meta charset="utf-8"><title>locator ops</title></head>
<body>
  <input id="name-input" type="text" value="Hello PlayRight" />
  <textarea id="bio">Line one and two</textarea>
  <p id="para">Selectable paragraph text</p>
  <div class="item">Item A</div>
  <div class="item">Item B</div>
  <button id="tap-btn" style="width:120px;height:48px;">Tap Me</button>
  <div id="log"></div>
  <script>
    window.__events = [];
    const input = document.getElementById('name-input');
    input.addEventListener('focus', () => window.__events.push('input:focus'));
    input.addEventListener('blur', () => window.__events.push('input:blur'));

    const btn = document.getElementById('tap-btn');
    btn.addEventListener('touchstart', (e) => {
      window.__events.push('touchstart:' + (e.shiftKey ? 'shift' : 'plain'));
    });
    btn.addEventListener('touchend', () => window.__events.push('touchend'));
    btn.addEventListener('click', () => window.__events.push('click'));
  </script>
</body>
</html>"#
                            .to_string(),
                    ),
                    "/favicon.ico" => ("204 No Content", "image/x-icon", String::new()),
                    _ => ("404 Not Found", "text/plain", "not found".to_string()),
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
    fn new(name: &str, base: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("pr-loc-ops-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let runtime_dir = dir.join("runtime");
        let project_dir = dir.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        let env = Self {
            runtime_dir,
            project_dir,
        };
        env.write(
            "playright.config.ts",
            &format!(
                "import {{ defineConfig }} from '@crewkit/playright';\n\
                 export default defineConfig({{\n  testDir: './tests',\n  workers: 1,\n  \
                 use: {{ baseURL: '{base}' }},\n  projects: [\n{projects}  ],\n}});\n",
                projects = PROJECTS
                    .iter()
                    .map(|p| format!("    {{ name: '{p}', use: {{ engine: '{p}' }} }},\n"))
                    .collect::<String>()
            ),
        );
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
        self.command(args).output().expect("failed to execute playright")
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
        let _ = std::fs::remove_dir_all(self.runtime_dir.parent().unwrap());
    }
}

fn assert_passed_on_all_engines(report: &Value, titles: &[&str]) {
    let tests = report["tests"].as_array().expect("tests array");
    let mut failures = Vec::new();
    for title in titles {
        for &engine in PROJECTS {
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
        titles.len() * PROJECTS.len(),
        "unexpected test count: {tests:#?}"
    );
}

#[test]
fn locator_blur_tap_select_text_and_highlight() {
    let base = start_server();
    let env = RunnerEnv::new("all", &base);

    env.write(
        "tests/locator-ops.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';

test('locator.blur removes focus and fires blur event', async ({ page }) => {
  await page.goto('/ops');
  const input = page.locator('#name-input');
  await input.focus();
  await expect(input).toBeFocused();

  await input.blur();
  await expect(input).not.toBeFocused();

  const events = await page.evaluate(() => (window as any).__events as string[]);
  expect(events).toContain('input:focus');
  expect(events).toContain('input:blur');
});

test('locator.selectText selects text in paragraph, input, and textarea', async ({ page }) => {
  await page.goto('/ops');

  await page.locator('#para').selectText();
  const paraSel = await page.evaluate(() => window.getSelection()?.toString() ?? '');
  expect(paraSel).toBe('Selectable paragraph text');

  await page.locator('#name-input').selectText();
  const inputSel = await page.evaluate(() => {
    const el = document.getElementById('name-input') as HTMLInputElement;
    return { start: el.selectionStart, end: el.selectionEnd, len: el.value.length };
  });
  expect(inputSel.start).toBe(0);
  expect(inputSel.end).toBe(inputSel.len);

  await page.locator('#bio').selectText();
  const bioSel = await page.evaluate(() => {
    const el = document.getElementById('bio') as HTMLTextAreaElement;
    return { start: el.selectionStart, end: el.selectionEnd, len: el.value.length };
  });
  expect(bioSel.start).toBe(0);
  expect(bioSel.end).toBe(bioSel.len);
});

test('locator.highlight renders non-intrusive overlay and replaces previous highlight', async ({ page }) => {
  await page.goto('/ops');

  // Multiple matches are all highlighted without strict-mode failure.
  await page.locator('.item').highlight();
  const first = await page.evaluate(() => {
    const host = document.querySelector('x-pr-highlight[data-playright-highlight]');
    return {
      exists: !!host,
      count: host?.getAttribute('data-playright-highlight-count'),
      ariaHidden: host?.getAttribute('aria-hidden'),
      shadowOpen: !!(host as any)?.shadowRoot,
    };
  });
  expect(first.exists).toBe(true);
  expect(first.count).toBe('2');
  expect(first.ariaHidden).toBe('true');
  expect(first.shadowOpen).toBe(false);

  // Highlighting a different locator replaces the overlay.
  await page.locator('#para').highlight();
  const second = await page.evaluate(() => {
    const hosts = document.querySelectorAll('x-pr-highlight[data-playright-highlight]');
    return {
      hostCount: hosts.length,
      highlightedCount: hosts[0]?.getAttribute('data-playright-highlight-count'),
    };
  });
  expect(second.hostCount).toBe(1);
  expect(second.highlightedCount).toBe('1');

  // Highlighting 0 matches clears any existing overlay without throwing.
  await page.locator('#does-not-exist').highlight();
  const cleared = await page.evaluate(
    () => document.querySelectorAll('x-pr-highlight[data-playright-highlight]').length
  );
  expect(cleared).toBe(0);
});

test('locator.tap rejects without hasTouch and dispatches touch events with hasTouch on Chromium', async ({ page, browser, browserName }) => {
  await page.goto('/ops');

  // Default context has hasTouch: false -> tap() must reject immediately with Playwright's message.
  let tapErr = '';
  try {
    await page.locator('#tap-btn').tap();
  } catch (err) {
    tapErr = err instanceof Error ? err.message : String(err);
  }
  expect(tapErr).toContain('hasTouch');

  if (browserName === 'webkit') {
    return;
  }

  const touchCtx = await browser.newContext({ hasTouch: true });
  const touchPage = await touchCtx.newPage();
  await touchPage.goto('/ops');

  // trial: true performs checks without dispatching touch events.
  await touchPage.locator('#tap-btn').tap({ trial: true });
  const afterTrial = await touchPage.evaluate(() => (window as any).__events as string[]);
  expect(afterTrial).toEqual([]);

  // Real tap dispatches touchstart + touchend (+ click) and respects modifiers.
  await touchPage.locator('#tap-btn').tap({ modifiers: ['Shift'] });
  const events = await touchPage.evaluate(() => (window as any).__events as string[]);
  expect(events).toContain('touchstart:shift');
  expect(events).toContain('touchend');

  await touchCtx.close();
});
"#,
    );

    let report = env.test_json(&["tests/locator-ops.spec.ts"]);
    assert_passed_on_all_engines(
        &report,
        &[
            "locator.blur removes focus and fires blur event",
            "locator.selectText selects text in paragraph, input, and textarea",
            "locator.highlight renders non-intrusive overlay and replaces previous highlight",
            "locator.tap rejects without hasTouch and dispatches touch events with hasTouch on Chromium",
        ],
    );
}

#[test]
fn locator_click_with_touch_enabled() {
    let env = RunnerEnv::new("touch-click", "http://localhost");
    env.write(
        "tests/touch-click.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';

test.use({ hasTouch: true });

test('locator.click remains a mouse click with hasTouch', async ({ page, context }) => {
  for (const p of [page, await context.newPage()]) {
    await p.setContent(`<button onclick="this.textContent='ok'"
      onpointerdown="this.dataset.pointer=event.pointerType">Add</button>`);
    const button = p.getByRole('button');
    await expect(button).toBeVisible();
    await button.click();
    await expect(button).toHaveText('ok');
    await expect(button).toHaveAttribute('data-pointer', 'mouse');
  }
});
"#,
    );
    let report = env.test_json(&["tests/touch-click.spec.ts", "--project", "chromium"]);
    assert_eq!(report["tests"][0]["status"], "passed", "{report:#}");
}
