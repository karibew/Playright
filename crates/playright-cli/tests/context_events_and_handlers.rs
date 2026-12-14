//! Acceptance tests for GitHub issues #46 (`context.on`/`once`/`off`/`waitForEvent`
//! across existing and newly created pages) and #48 (`page.addLocatorHandler` /
//! `page.removeLocatorHandler`) across Chromium and WebKit.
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
<head>
  <meta charset="utf-8">
  <title>Events & Locator Handlers</title>
  <style>
    .overlay {
      display: none;
      position: fixed;
      inset: 0;
      background: rgba(0, 0, 0, 0.7);
      z-index: 100;
      align-items: center;
      justify-content: center;
    }
    .overlay.visible {
      display: flex;
    }
    #overlay-2 {
      z-index: 110;
    }
    #sticky-banner {
      display: none;
      position: fixed;
      bottom: 0;
      right: 0;
      width: 120px;
      height: 30px;
      background: #eee;
      z-index: 50;
    }
    #sticky-banner.visible {
      display: block;
    }
  </style>
</head>
<body>
  <h1 id="heading">Main Page</h1>
  <button id="open-popup">Open Popup</button>
  <button id="action-btn">Do Action</button>
  <span id="action-count">0</span>
  <div id="delayed-host"></div>

  <div id="cookie-overlay" class="overlay">
    <button id="accept-cookies">Accept Cookies</button>
  </div>

  <div id="overlay-2" class="overlay">
    <button id="dismiss-2">Dismiss Second</button>
  </div>

  <div id="sticky-banner">Promo</div>

  <script>
    let clicks = 0;
    document.getElementById('action-btn').addEventListener('click', () => {
      clicks += 1;
      document.getElementById('action-count').textContent = String(clicks);
    });
    document.getElementById('open-popup').addEventListener('click', () => {
      window.open('/popup', '_blank');
    });
    document.getElementById('accept-cookies').addEventListener('click', () => {
      document.getElementById('cookie-overlay').classList.remove('visible');
      if (window.__chainSecondOverlay) {
        window.__chainSecondOverlay = false;
        document.getElementById('overlay-2').classList.add('visible');
      }
    });
    document.getElementById('dismiss-2').addEventListener('click', () => {
      document.getElementById('overlay-2').classList.remove('visible');
    });
  </script>
</body>
</html>"##;

const POPUP_PAGE: &str = r##"<!doctype html>
<html>
<head><meta charset="utf-8"><title>Popup Page</title></head>
<body>
  <h1 id="popup-heading">Popup Loaded</h1>
  <script>
    console.log('popup-boot');
  </script>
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
                    "/popup" => respond(&mut socket, "200 OK", html, POPUP_PAGE),
                    "/api/ping" => respond(&mut socket, "200 OK", "application/json", r#"{"ok":true}"#),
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
        let dir = std::env::temp_dir().join(format!(
            "pr-ev-{name}-{}-{id}",
            std::process::id()
        ));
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

fn engines() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        &["chromium", "webkit"]
    } else {
        &["chromium"]
    }
}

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
                        .take(5)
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

const CONTEXT_EVENTS_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
import type { Page } from '@crewkit/playright';

test('context.on page fires for newPage and popups and respects once and off', async ({ page, context, browser }) => {
  await page.goto('/');

  const seen: Page[] = [];
  const onPage = (p: Page) => { seen.push(p); };
  let onceCount = 0;
  context.on('page', onPage);
  context.once('page', () => { onceCount += 1; });

  // newPage() emits 'page'
  const tab = await context.newPage();
  expect(seen.length).toBe(1);
  expect(seen[0] === tab).toBe(true);
  expect(onceCount).toBe(1);

  // popup emits 'page' and resolves waitForEvent('page')
  const popupPromise = context.waitForEvent('page');
  await page.locator('#open-popup').click();
  const popup = await popupPromise;
  expect(seen.length).toBe(2);
  expect(seen[1] === popup).toBe(true);
  expect(onceCount).toBe(1);

  // off() stops delivery
  context.off('page', onPage);
  const tab2 = await context.newPage();
  expect(seen.length).toBe(2);
  await tab2.close();
  await popup.close();
  await tab.close();

  // browser.newContext() defers primary page; first newPage() emits 'page' and close emits 'close'
  const fresh = await browser.newContext();
  const freshPages: Page[] = [];
  let closedCtx: unknown = null;
  fresh.on('page', (p) => { freshPages.push(p); });
  fresh.on('close', (c) => { closedCtx = c; });
  const fp = await fresh.newPage();
  expect(freshPages.length).toBe(1);
  expect(freshPages[0] === fp).toBe(true);
  await fresh.close();
  expect(closedCtx === fresh).toBe(true);
});

test('context.on console and pageerror forward from existing and new pages', async ({ page, context }) => {
  await page.goto('/');

  const logs: Array<{ text: string; type: string; fromPrimary: boolean }> = [];
  const errors: string[] = [];
  const onConsole = (msg: { text(): string; type(): string; page(): Page }) => {
    logs.push({ text: msg.text(), type: msg.type(), fromPrimary: msg.page() === page });
  };
  const onError = (err: Error) => {
    errors.push(err.message);
  };
  context.on('console', onConsole);
  context.on('pageerror', onError);

  await page.evaluate(() => {
    console.warn('primary-warn');
    setTimeout(() => { throw new Error('primary-boom'); }, 20);
  });

  const page2 = await context.newPage();
  await page2.goto('/');
  await page2.evaluate(() => {
    console.log('second-log');
    setTimeout(() => { throw new Error('second-boom'); }, 20);
  });

  await expect.poll(
    () => logs.some((l) => l.text.includes('primary-warn') && l.type === 'warning' && l.fromPrimary),
    { timeout: 3000 }
  ).toBe(true);
  await expect.poll(
    () => logs.some((l) => l.text.includes('second-log') && l.type === 'log' && !l.fromPrimary),
    { timeout: 3000 }
  ).toBe(true);
  await expect.poll(
    () => errors.some((e) => e.includes('primary-boom')),
    { timeout: 3000 }
  ).toBe(true);
  await expect.poll(
    () => errors.some((e) => e.includes('second-boom')),
    { timeout: 3000 }
  ).toBe(true);

  // off() detaches forwarding
  const countBefore = logs.length;
  context.off('console', onConsole);
  await page.evaluate(() => console.log('after-off'));
  await page2.evaluate(() => console.log('after-off-2'));
  expect(logs.length).toBe(countBefore);
  await page2.close();
});

test('context.on request response requestfinished and dialog forward across pages', async ({ page, context }) => {
  await page.goto('/');

  const reqUrls: string[] = [];
  const resEntries: Array<{ url: string; status: number }> = [];
  const finishedUrls: string[] = [];
  context.on('request', (req) => { reqUrls.push(req.url()); });
  context.on('response', (res) => { resEntries.push({ url: res.url(), status: res.status() }); });
  context.on('requestfinished', (req) => { finishedUrls.push(req.url()); });

  await page.evaluate(() => fetch('/api/ping?from=p1').then((r) => r.text()));

  const page2 = await context.newPage();
  await page2.goto('/');
  await page2.evaluate(() => fetch('/api/ping?from=p2').then((r) => r.text()));

  expect(reqUrls.some((u) => u.includes('/api/ping?from=p1'))).toBe(true);
  expect(reqUrls.some((u) => u.includes('/api/ping?from=p2'))).toBe(true);
  expect(resEntries.some((r) => r.url.includes('/api/ping?from=p1') && r.status === 200)).toBe(true);
  expect(resEntries.some((r) => r.url.includes('/api/ping?from=p2') && r.status === 200)).toBe(true);
  expect(finishedUrls.some((u) => u.includes('/api/ping?from=p1'))).toBe(true);
  expect(finishedUrls.some((u) => u.includes('/api/ping?from=p2'))).toBe(true);

  // context.waitForEvent('response', predicate)
  const waitRes = context.waitForEvent('response', (r) => r.url().includes('/api/ping?from=wait'));
  await page2.evaluate(() => fetch('/api/ping?from=wait').then((r) => r.text()));
  const matched = await waitRes;
  expect(matched.status()).toBe(200);

  // context.on('dialog') handles dialogs across pages
  const dialogMsgs: string[] = [];
  context.on('dialog', async (d) => {
    dialogMsgs.push(d.message());
    await d.accept('from-context');
  });
  const ans1 = await page.evaluate(() => window.prompt('ask-1'));
  const ans2 = await page2.evaluate(() => window.prompt('ask-2'));
  expect(ans1).toBe('from-context');
  expect(ans2).toBe('from-context');
  expect(dialogMsgs).toEqual(['ask-1', 'ask-2']);

  await page2.close();
});
"#;

const LOCATOR_HANDLERS_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
import type { Locator } from '@crewkit/playright';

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

test('addLocatorHandler dismisses overlays before actions including chained overlays', async ({ page }) => {
  await page.goto('/');

  const overlay1 = page.locator('#cookie-overlay');
  const overlay2 = page.locator('#overlay-2');
  const order: string[] = [];
  let receivedLocator: Locator | null = null;

  // Register overlay2 first to verify multi-pass loop catches overlay2 revealed after overlay1 hides
  await page.addLocatorHandler(overlay2, async (loc) => {
    order.push('overlay2');
    await loc.locator('#dismiss-2').click();
  });
  await page.addLocatorHandler(overlay1, async (loc) => {
    order.push('overlay1');
    receivedLocator = loc;
    await loc.locator('#accept-cookies').click();
  });

  await page.evaluate(() => {
    (window as any).__chainSecondOverlay = true;
    document.getElementById('cookie-overlay')!.classList.add('visible');
  });

  await page.locator('#action-btn').click();
  expect(receivedLocator === overlay1).toBe(true);
  expect(order).toEqual(['overlay1', 'overlay2']);
  expect(await page.locator('#action-count').textContent()).toBe('1');
  expect(await overlay1.isVisible()).toBe(false);
  expect(await overlay2.isVisible()).toBe(false);
});

test('addLocatorHandler intercepts overlay appearing mid-action', async ({ page }) => {
  await page.goto('/');

  let dismissed = 0;
  await page.addLocatorHandler(page.locator('#cookie-overlay'), async () => {
    dismissed += 1;
    await page.locator('#accept-cookies').click();
  });

  // Schedule an overlay at 80ms and the target button at 200ms while click() is waiting
  await page.evaluate(() => {
    setTimeout(() => {
      document.getElementById('cookie-overlay')!.classList.add('visible');
    }, 80);
    setTimeout(() => {
      const btn = document.createElement('button');
      btn.id = 'delayed-btn';
      btn.textContent = 'Delayed';
      btn.addEventListener('click', () => {
        btn.setAttribute('data-clicked', 'yes');
      });
      document.getElementById('delayed-host')!.appendChild(btn);
    }, 200);
  });

  await page.locator('#delayed-btn').click({ timeout: 4000 });
  expect(dismissed).toBe(1);
  expect(await page.locator('#delayed-btn').getAttribute('data-clicked')).toBe('yes');
});

test('addLocatorHandler respects times and removeLocatorHandler including self-removal', async ({ page }) => {
  await page.goto('/');

  let runs = 0;
  await page.addLocatorHandler(
    page.locator('#cookie-overlay'),
    async () => {
      runs += 1;
      await page.locator('#accept-cookies').click();
    },
    { times: 2 }
  );

  // Run 1
  await page.evaluate(() => document.getElementById('cookie-overlay')!.classList.add('visible'));
  await page.locator('#action-btn').click();
  expect(runs).toBe(1);

  // Run 2 (exhausts times: 2)
  await page.evaluate(() => document.getElementById('cookie-overlay')!.classList.add('visible'));
  await page.locator('#action-btn').click();
  expect(runs).toBe(2);

  // 3rd time: handler auto-removed, so click fails because overlay obscures button
  await page.evaluate(() => document.getElementById('cookie-overlay')!.classList.add('visible'));
  await expectRejects(page.locator('#action-btn').click({ timeout: 300 }), /obscured/i);
  expect(runs).toBe(2);

  // Dismiss manually, register again, then remove with a fresh equivalent locator
  await page.locator('#accept-cookies').click();
  let runsAfterReadd = 0;
  await page.addLocatorHandler(page.locator('#cookie-overlay'), async () => {
    runsAfterReadd += 1;
    await page.locator('#accept-cookies').click();
  });
  await page.removeLocatorHandler(page.locator('#cookie-overlay'));
  await page.evaluate(() => document.getElementById('cookie-overlay')!.classList.add('visible'));
  await expectRejects(page.locator('#action-btn').click({ timeout: 300 }), /obscured/i);
  expect(runsAfterReadd).toBe(0);

  // Self-removal from inside the handler must not deadlock
  let selfRuns = 0;
  await page.addLocatorHandler(page.locator('#cookie-overlay'), async (loc) => {
    selfRuns += 1;
    await page.removeLocatorHandler(loc);
    await page.locator('#accept-cookies').click();
  });
  await page.locator('#action-btn').click();
  expect(selfRuns).toBe(1);
  await page.evaluate(() => document.getElementById('cookie-overlay')!.classList.add('visible'));
  await expectRejects(page.locator('#action-btn').click({ timeout: 300 }), /obscured/i);
  expect(selfRuns).toBe(1);
});

test('addLocatorHandler handles noWaitAfter, force bypass, wait-for-hidden timeout, and error propagation', async ({ page }) => {
  await page.goto('/');

  await page.evaluate(() => document.getElementById('sticky-banner')!.classList.add('visible'));

  // noWaitAfter: true runs once per action without waiting for banner to hide
  let bannerCalls = 0;
  await page.addLocatorHandler(
    page.locator('#sticky-banner'),
    async () => {
      bannerCalls += 1;
    },
    { noWaitAfter: true }
  );
  await page.locator('#action-btn').click();
  expect(bannerCalls).toBe(1);

  // force: true bypasses locator handlers
  await page.locator('#action-btn').click({ force: true });
  expect(bannerCalls).toBe(1);

  await page.removeLocatorHandler(page.locator('#sticky-banner'));

  // Default noWaitAfter: false times out if handler does not hide the overlay
  await page.addLocatorHandler(page.locator('#sticky-banner'), async () => {
    // intentionally does not hide #sticky-banner
  });
  await expectRejects(page.locator('#action-btn').click({ timeout: 350 }), /Timeout/i);
  await page.removeLocatorHandler(page.locator('#sticky-banner'));

  // Error thrown by handler propagates directly to the action
  await page.addLocatorHandler(page.locator('#sticky-banner'), async () => {
    throw new Error('handler boom');
  });
  await expectRejects(page.locator('#action-btn').click({ timeout: 2000 }), /handler boom/);
});
"#;

#[test]
fn test_context_events_and_locator_handlers() {
    let base = start_server();
    let env = RunnerEnv::new("46-48", &base);
    env.write("tests/context-events.spec.ts", CONTEXT_EVENTS_SPEC);
    env.write("tests/locator-handlers.spec.ts", LOCATOR_HANDLERS_SPEC);
    let report = env.test_json(&[
        "tests/context-events.spec.ts",
        "tests/locator-handlers.spec.ts",
    ]);
    assert_passed_on_all_engines(
        &report,
        &[
            "context.on page fires for newPage and popups and respects once and off",
            "context.on console and pageerror forward from existing and new pages",
            "context.on request response requestfinished and dialog forward across pages",
            "addLocatorHandler dismisses overlays before actions including chained overlays",
            "addLocatorHandler intercepts overlay appearing mid-action",
            "addLocatorHandler respects times and removeLocatorHandler including self-removal",
            "addLocatorHandler handles noWaitAfter, force bypass, wait-for-hidden timeout, and error propagation",
        ],
    );
}
