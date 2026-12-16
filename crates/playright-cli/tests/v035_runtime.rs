//! v0.3.5 Playwright parity of the test runtime, on Chromium and WebKit:
//!
//! 1. runner: `describe.configure({ mode: 'serial', retries })`, test details (tags,
//!    annotations), `testInfo.attach` / `outputPath` / `workerIndex`, `workerInfo` in hooks;
//! 2. request contexts: the `request` fixture's cookie jar (seeded from `storageState`, fed by
//!    `Set-Cookie` on every redirect hop), `page.request` / `context.request` sharing the
//!    browser context's cookies, `playwright.request.newContext()` inheriting the `use`
//!    options, `dispose()`, richer responses, `form` / `multipart` bodies;
//! 3. fixtures: `browserName`, `browser.newContext()`, and option fixtures overridden with
//!    `test.extend` reaching the browser context and the `request` fixture;
//! 4. `page.clock` (Playwright's injected fake timers), with actions still working while the
//!    clock is paused;
//! 5. routing: `route.fetch()` + `fulfill({ response, json })`, `route.fallback()`,
//!    `unroute(url, handler)`, `context.route()` on pages opened later, abort codes, URL
//!    predicates (`(url: URL) => boolean`) in `route` / `unroute`;
//! 6. the frame tree: `page.frames()`, `frame()`, `mainFrame()`, `parentFrame()`, `title()`.
//!
//! Expected values follow Playwright 1.65.2 semantics (fixtures in its `index.ts`, clock in
//! `server/clock.ts`, routes in `client/network.ts`).
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

const ITEMS_PAGE: &str = r#"<!doctype html><title>items</title><p id="items">loading</p>
<script>
fetch('/api/items').then(r => r.json()).then(a => { document.getElementById('items').textContent = a.join(','); })
  .catch(() => { document.getElementById('items').textContent = 'error'; });
</script>"#;

const CLOCK_PAGE: &str = r#"<!doctype html><title>clock</title>
<p id="now"></p><p id="later">waiting</p><p id="clicked">no</p>
<button id="btn">Start</button>
<script>
document.getElementById('now').textContent = new Date().toISOString();
document.getElementById('btn').addEventListener('click', () => {
  document.getElementById('clicked').textContent = 'yes';
  setTimeout(() => { document.getElementById('later').textContent = 'fired'; }, 5000);
});
</script>"#;

const FRAMES_PAGE: &str = r#"<!doctype html><title>frames</title><h1>Top</h1>
<iframe name="outer" title="Outer" src="/frame-a"></iframe>"#;
const FRAME_A: &str = r#"<!doctype html><title>Frame A</title><p>A</p><iframe title="Inner" src="/frame-b"></iframe>"#;
const FRAME_B: &str = r#"<!doctype html><title>Frame B</title><figure><figcaption>Chart</figcaption></figure>"#;

struct Req {
    method: String,
    path: String,
    raw_path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Req {
    fn header(&self, name: &str) -> String {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    }
}

fn read_request(socket: &mut std::net::TcpStream) -> Option<Req> {
    let mut data = Vec::new();
    let mut buf = [0u8; 8192];
    let head_end = loop {
        let n = socket.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&buf[..n]);
        if let Some(i) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&data[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let first = lines.next()?.to_string();
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let raw_path = parts.next()?.to_string();
    let path = raw_path.split('?').next()?.to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':').map(|(k, v)| (k.trim().to_string(), v.trim().to_string())))
        .collect();
    let len: usize = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    while data.len() < head_end + len {
        let n = socket.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
    }
    let body = String::from_utf8_lossy(&data[head_end..]).to_string();
    Some(Req { method, path, raw_path, headers, body })
}

fn respond(socket: &mut std::net::TcpStream, status: &str, extra: &[(&str, &str)], ctype: &str, body: &str) {
    let mut head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = socket.write_all(head.as_bytes());
    let _ = socket.write_all(body.as_bytes());
}

fn start_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { continue };
            std::thread::spawn(move || {
                let Some(req) = read_request(&mut socket) else { return };
                let html = "text/html; charset=utf-8";
                let json = "application/json";
                let echo = || {
                    serde_json::json!({
                        "method": req.method,
                        "cookie": req.header("cookie"),
                        "ns": req.header("x-ns"),
                        "ctype": req.header("content-type"),
                        "body": req.body,
                    })
                    .to_string()
                };
                match req.path.as_str() {
                    "/echo" => respond(&mut socket, "200 OK", &[], json, &echo()),
                    "/login-fail" => respond(&mut socket, "401 Unauthorized", &[("Set-Cookie", "sid=cookie-secret-77; Path=/")], json, "{}"),
                    "/logout" => respond(&mut socket, "200 OK", &[("Set-Cookie", "sid=; Path=/; Max-Age=0")], json, "{}"),
                    "/see-other" => respond(&mut socket, "303 See Other", &[("Location", "/echo")], "text/plain", ""),
                    "/hop2" => respond(&mut socket, "302 Found", &[("Location", "/redirect-cookie")], "text/plain", ""),
                    "/query" => respond(&mut socket, "200 OK", &[], json, &serde_json::json!({ "url": req.raw_path }).to_string()),
                    "/set-cookie" => respond(&mut socket, "200 OK", &[("Set-Cookie", "sid=abc; Path=/; HttpOnly")], json, "{}"),
                    "/redirect-cookie" => respond(
                        &mut socket,
                        "302 Found",
                        &[("Set-Cookie", "hop=1; Path=/"), ("Location", "/echo")],
                        "text/plain",
                        "",
                    ),
                    "/ns-page" => respond(
                        &mut socket,
                        "200 OK",
                        &[],
                        html,
                        &format!("<!doctype html><title>ns</title><p id=\"ns\">{}</p>", req.header("x-ns")),
                    ),
                    "/items-page" => respond(&mut socket, "200 OK", &[], html, ITEMS_PAGE),
                    "/api/items" => respond(&mut socket, "200 OK", &[], json, "[1,2]"),
                    "/api/slow" => {
                        std::thread::sleep(std::time::Duration::from_millis(800));
                        respond(&mut socket, "200 OK", &[], json, r#"{"slow":true}"#);
                    }
                    "/api/hang" => {
                        std::thread::sleep(std::time::Duration::from_secs(15));
                        respond(&mut socket, "200 OK", &[], "text/plain", "done");
                    }
                    "/clock" => respond(&mut socket, "200 OK", &[], html, CLOCK_PAGE),
                    "/frames" => respond(&mut socket, "200 OK", &[], html, FRAMES_PAGE),
                    "/frame-a" => respond(&mut socket, "200 OK", &[], html, FRAME_A),
                    "/frame-b" => respond(&mut socket, "200 OK", &[], html, FRAME_B),
                    "/favicon.ico" => respond(&mut socket, "204 No Content", &[], "image/x-icon", ""),
                    _ => respond(&mut socket, "404 Not Found", &[], "text/plain", "not found"),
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
    /// A project with a Chromium and a WebKit project sharing `use` (`baseURL`, a header and a
    /// `storageState` holding one cookie for the server).
    fn new(name: &str, base: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("pr-v035r-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let runtime_dir = dir.join("runtime");
        let project_dir = dir.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        let env = Self { runtime_dir, project_dir };
        env.write(
            "state.json",
            &serde_json::json!({
                "cookies": [{
                    "name": "seed", "value": "1", "domain": "127.0.0.1", "path": "/",
                    "expires": -1, "httpOnly": false, "secure": false, "sameSite": "Lax"
                }],
                "origins": []
            })
            .to_string(),
        );
        env.write(
            "playright.config.ts",
            &format!(
                "import {{ defineConfig }} from '@crewkit/playright';\n\
                 export default defineConfig({{\n  testDir: './tests',\n  workers: 1,\n  \
                 use: {{ baseURL: '{base}', storageState: 'state.json', extraHTTPHeaders: {{ 'x-ns': 'from-config' }} }},\n  \
                 projects: [\n{projects}  ],\n}});\n",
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
            .env("PLAYRIGHT_MAX_WORKERS", "2")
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
        // `PLAYRIGHT_TEST_JS_RUNTIME=node cargo test …` replays this file on Node (the built
        // `dist/`), the runtime npm users get, instead of Bun.
        if let Ok(runtime) = std::env::var("PLAYRIGHT_TEST_JS_RUNTIME") {
            cmd.env("PLAYRIGHT_JS_RUNTIME", runtime);
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("failed to execute playright")
    }

    fn text(out: &Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    fn test_json(&self, args: &[&str]) -> Value {
        let mut full = vec!["test"];
        full.extend_from_slice(args);
        full.push("--json");
        let out = self.run(&full);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let start = stdout.find("{\n  \"stats\"").unwrap_or_else(|| {
            panic!("no JSON report for {args:?}:\n{}", Self::text(&out))
        });
        serde_json::from_str(&stdout[start..])
            .unwrap_or_else(|e| panic!("bad JSON report for {args:?}: {e}\n{}", Self::text(&out)))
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

/// The engines every spec runs on: WebKit exists only on macOS.
const PROJECTS: &[&str] = if cfg!(target_os = "macos") { &["chromium", "webkit"] } else { &["chromium"] };

/// Each title has the given status on every engine, and nothing else ran.
fn assert_statuses(report: &Value, expected: &[(&str, &str)]) {
    let tests = report["tests"].as_array().expect("tests array");
    for (title, status) in expected {
        for engine in PROJECTS {
            let r = tests
                .iter()
                .find(|t| t["title"] == *title && t["engine"] == *engine)
                .unwrap_or_else(|| panic!("no result titled {title:?} on {engine} in {report:#}"));
            assert_eq!(r["status"], *status, "{title} on {engine}: {r:#}");
        }
    }
    assert_eq!(tests.len(), expected.len() * PROJECTS.len(), "unexpected test count in {report:#}");
}

fn passed<'a>(titles: &[&'a str]) -> Vec<(&'a str, &'a str)> {
    titles.iter().map(|t| (*t, "passed")).collect()
}

const RUNNER_SPEC: &str = r#"import fs from 'node:fs';
import { test, expect } from '@crewkit/playright';

test.describe('serial group', () => {
  test.describe.configure({ mode: 'serial' });
  test('s1 passes', async () => {});
  test('s2 fails', async () => { expect(1).toBe(2); });
  test('s3 is skipped after a failure', async () => {});
});

// Playwright 1.65.2: the test that runs a failing beforeAll fails, the rest of its group is skipped.
test.describe('failing beforeAll', () => {
  test.beforeAll(() => { throw new Error('boom'); });
  test('b1 fails with the hook', async () => {});
  test('b2 is skipped', async () => {});
});

test.describe('failing beforeAll, serial', () => {
  test.describe.configure({ mode: 'serial' });
  test.beforeAll(() => { throw new Error('boom'); });
  test('c1 fails with the hook', async () => {});
  test('c2 is skipped', async () => {});
});

test.describe('retried', () => {
  test.describe.configure({ retries: 1 });
  test('r1 passes on its retry', async ({}, testInfo) => {
    expect(testInfo.retry).toBe(1);
  });
});

test('details, attachments and worker indexes', { tag: ['@smoke'], annotation: { type: 'issue', description: 'ISSUE-1' } }, async ({}, testInfo) => {
  expect(testInfo.tags).toContain('@smoke');
  expect(testInfo.annotations).toContainEqual({ type: 'issue', description: 'ISSUE-1' });
  const file = testInfo.outputPath('sub', 'a.txt');
  fs.writeFileSync(file, 'x');
  expect(fs.readFileSync(file, 'utf8')).toBe('x');
  await testInfo.attach('note', { body: 'hello', contentType: 'text/plain' });
  expect(testInfo.attachments.map((a) => a.name)).toEqual(['note']);
  expect(testInfo.workerIndex).toBeGreaterThanOrEqual(0);
  expect(testInfo.parallelIndex).toBe(0);
  expect(process.env.TEST_WORKER_INDEX).toBe(String(testInfo.workerIndex));
});

test.describe('hooks', () => {
  let seen = '';
  test.beforeAll(async ({ browserName, baseURL }, workerInfo) => {
    seen = `${workerInfo.project.name}:${browserName}:${baseURL ? 'base' : 'none'}`;
  });
  test('workerInfo and worker fixtures in beforeAll', async ({ browserName }) => {
    expect(seen).toBe(`${browserName}:${browserName}:base`);
  });
});
"#;

const REQUEST_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test('request fixture: storageState cookies and Set-Cookie across redirects', async ({ request, baseURL }) => {
  const res = await request.get('/redirect-cookie');
  expect(res.url()).toBe(baseURL + '/echo');
  const body = await res.json();
  expect(body.cookie).toContain('seed=1');
  expect(body.cookie).toContain('hop=1');
  expect(body.ns).toBe('from-config');
  const state = await request.storageState();
  expect(state.cookies.map((c) => c.name).sort()).toEqual(['hop', 'seed']);
});

test('page.request and context.request share the browser cookies', async ({ page, context, baseURL }) => {
  await page.request.get('/set-cookie');
  expect((await context.cookies()).map((c) => c.name)).toContain('sid');
  await page.goto('/echo');
  expect(await page.locator('body').textContent()).toContain('sid=abc');
  await context.addCookies([{ name: 'added', value: '1', url: baseURL! }]);
  const echo = await (await context.request.get('/echo')).json();
  expect(echo.cookie).toContain('added=1');
});

test('playwright.request.newContext inherits use options; dispose', async ({ playwright }) => {
  const inherited = await playwright.request.newContext();
  const echo = await (await inherited.get('/echo')).json();
  expect(echo.ns).toBe('from-config');
  expect(echo.cookie).toContain('seed=1');
  const own = await playwright.request.newContext({
    storageState: { cookies: [], origins: [] },
    extraHTTPHeaders: { 'x-ns': 'own' },
  });
  const ownEcho = await (await own.get('/echo')).json();
  expect(ownEcho.ns).toBe('own');
  expect(ownEcho.cookie).toBe('');
  await inherited.dispose();
  let error = '';
  try {
    await inherited.get('/echo');
  } catch (e) {
    error = String(e);
  }
  expect(error).toContain('disposed');
});

test('cookie deletions reach the jar and the browser context', async ({ page, context, request }) => {
  await page.request.get('/set-cookie');
  expect((await context.cookies()).map((c) => c.name)).toContain('sid');
  await page.request.get('/logout');
  expect((await context.cookies()).map((c) => c.name)).not.toContain('sid');
  await request.get('/set-cookie');
  await request.get('/logout');
  expect((await request.storageState()).cookies.map((c) => c.name)).not.toContain('sid');
});

test('redirects: 303 turns a POST into a GET, maxRedirects, params', async ({ request }) => {
  const seeOther = await (await request.post('/see-other', { data: { a: 1 } })).json();
  expect(seeOther.method).toBe('GET');
  expect(seeOther.body).toBe('');
  expect(seeOther.ctype).toBe('');
  const raw = await request.get('/redirect-cookie', { maxRedirects: 0 });
  expect(raw.status()).toBe(302);
  let error = '';
  try {
    await request.get('/hop2', { maxRedirects: 1 });
  } catch (e) {
    error = String(e);
  }
  expect(error).toContain('Max redirect count');
  const q = await (await request.get('/query?a=0', { params: 'a=1&a=2' })).json();
  expect(q.url).toBe('/query?a=0&a=1&a=2');
  const kept = await request.get('/redirect-cookie', { maxRedirects: 0, failOnStatusCode: true });
  expect(kept.status()).toBe(302);
});

test('API responses, form and multipart bodies, failOnStatusCode', async ({ request }) => {
  const res = await request.get('/echo');
  expect(res.statusText()).toBe('OK');
  expect(res.headersArray()).toContainEqual({ name: 'content-type', value: 'application/json' });
  expect(await res.headerValue('Content-Type')).toBe('application/json');
  expect((await res.body()).length).toBeGreaterThan(0);
  const form = await (await request.post('/echo', { form: { a: '1', b: 'x y' } })).json();
  expect(form.body).toBe('a=1&b=x+y');
  expect(form.ctype).toBe('application/x-www-form-urlencoded');
  const fd = new FormData();
  fd.append('file', new Blob(['abc'], { type: 'text/plain' }), 'a.txt');
  const multi = await (await request.post('/echo', { multipart: fd })).json();
  expect(multi.ctype).toContain('multipart/form-data');
  expect(multi.body).toContain('filename="a.txt"');
  let error = '';
  try {
    await request.get('/missing', { failOnStatusCode: true });
  } catch (e) {
    error = String(e);
  }
  expect(error).toContain('404');
});
"#;

const FIXTURES_SPEC: &str = r#"import { test as base, expect } from '@crewkit/playright';

const test = base.extend<{}, { ns: string }>({
  ns: [async ({}, use, workerInfo) => { await use('ns-' + workerInfo.project.name); }, { scope: 'worker' }],
  extraHTTPHeaders: async ({ extraHTTPHeaders, ns }, use) => {
    await use({ ...extraHTTPHeaders, 'x-ns': ns });
  },
});

test('an overridden extraHTTPHeaders reaches the page and the request fixture', async ({ page, request, browserName }) => {
  await page.goto('/ns-page');
  await expect(page.locator('#ns')).toHaveText('ns-' + browserName);
  expect((await (await request.get('/echo')).json()).ns).toBe('ns-' + browserName);
});

test('browser.newContext is isolated and inherits use', async ({ browser, context, baseURL }) => {
  await context.addCookies([{ name: 'main', value: '1', url: baseURL! }]);
  const other = await browser.newContext();
  expect(other.pages()).toHaveLength(0);
  const page = await other.newPage();
  await page.goto('/echo');
  const text = await page.locator('body').textContent();
  expect(text).toContain('seed=1');
  expect(text).not.toContain('main=1');
  expect(browser.contexts()).toHaveLength(2);
  const echo = await (await other.request.get('/echo')).json();
  expect(echo.cookie).toContain('seed=1');
  expect(echo.cookie).not.toContain('main=1');
  await other.close();
  expect(browser.contexts()).toHaveLength(1);
});

test.describe('a page shared by a serial group', () => {
  test.describe.configure({ mode: 'serial' });
  let shared: import('@crewkit/playright').Page;
  test.beforeAll(async ({ browser }) => {
    shared = await browser.newPage();
  });
  test.afterAll(async () => {
    await shared.context().close();
  });
  test('first step opens the page', async () => {
    await shared.goto('/ns-page');
    await expect(shared.locator('#ns')).toHaveText('from-config');
  });
  test('second step sees the same page', async () => {
    expect(shared.url()).toContain('/ns-page');
  });
});

test.describe('a missing storageState file', () => {
  test.use({ storageState: 'missing.json' });
  test('fails the test that needs it', async ({ page }) => {
    await page.goto('/echo');
  });
});

test('the next test still runs', async ({ page }) => {
  await page.goto('/echo');
  expect(await page.locator('body').textContent()).toContain('seed=1');
});
"#;

const CLOCK_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test('clock.setFixedTime', async ({ page }) => {
  await page.clock.setFixedTime(new Date('2026-03-15T08:30:00Z'));
  await page.goto('/clock');
  await expect(page.locator('#now')).toHaveText('2026-03-15T08:30:00.000Z');
});

test('clock.install, pauseAt and runFor drive timers while actions keep working', async ({ page }) => {
  await page.clock.install({ time: new Date('2026-01-01T00:00:00Z') });
  await page.goto('/clock');
  await page.clock.pauseAt(new Date('2026-01-01T00:00:10Z'));
  await page.locator('#btn').click();
  await expect(page.locator('#clicked')).toHaveText('yes');
  await page.clock.runFor(4000);
  await expect(page.locator('#later')).toHaveText('waiting');
  await page.clock.runFor(1000);
  await expect(page.locator('#later')).toHaveText('fired');
  expect(await page.evaluate(() => new Date().toISOString())).toBe('2026-01-01T00:00:15.000Z');
});
"#;

const ROUTE_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
import type { Route } from '@crewkit/playright';

test('route.fetch and fulfill with a response and json', async ({ page }) => {
  await page.route('**/api/items', async (route) => {
    const res = await route.fetch();
    const items = await res.json();
    items.push(3);
    await route.fulfill({ response: res, json: items });
  });
  // The navigation waits for the routed request: route.fetch() must not wait for the navigation.
  const started = Date.now();
  await page.goto('/items-page');
  await expect(page.locator('#items')).toHaveText('1,2,3');
  expect(Date.now() - started).toBeLessThan(5000);
});

test('a handler may fulfill after it returns', async ({ page }) => {
  await page.route('**/api/items', (route) => {
    setTimeout(() => { void route.fulfill({ json: [5] }); }, 300);
  });
  await page.goto('/items-page');
  await expect(page.locator('#items')).toHaveText('5');
});

test('route.fallback and unroute by handler', async ({ page }) => {
  const seen: string[] = [];
  await page.route('**/api/items', async (route) => { seen.push('first'); await route.fulfill({ json: [9] }); });
  const second = async (route: Route) => { seen.push('second'); await route.fallback(); };
  await page.route('**/api/items', second);
  await page.goto('/items-page');
  await expect(page.locator('#items')).toHaveText('9');
  expect(seen).toEqual(['second', 'first']);
  await page.unroute('**/api/items', second);
  seen.length = 0;
  await page.reload();
  await expect(page.locator('#items')).toHaveText('9');
  expect(seen).toEqual(['first']);
});

test('context.route covers pages opened later; abort codes', async ({ context, page }) => {
  await context.route('**/api/items', (route) => route.fulfill({ json: [7] }));
  const second = await context.newPage();
  await second.goto('/items-page');
  await expect(second.locator('#items')).toHaveText('7');
  await page.route('**/api/items', (route) => route.abort('internetdisconnected'));
  await page.goto('/items-page');
  await expect(page.locator('#items')).toHaveText('error');
  let error = '';
  await page.route('**/api/other', async (route) => {
    try { await route.abort('nope'); } catch (e) { error = String(e); await route.abort(); }
  });
  await page.evaluate(() => fetch('/api/other').catch(() => {}));
  await expect.poll(() => error).toContain('Invalid error code');
});

test('route and unroute accept a URL predicate', async ({ context, page }) => {
  const seen: string[] = [];
  const isItems = (url: URL) => { seen.push(url.pathname); return url.pathname === '/api/items'; };
  await page.route(isItems, (route) => route.fulfill({ json: [4] }));
  await page.goto('/items-page');
  await expect(page.locator('#items')).toHaveText('4');
  expect(seen).toContain('/api/items');
  // Same predicate source, other closure: unroute matches functions by identity.
  await page.unroute((url: URL) => { seen.push(url.pathname); return url.pathname === '/api/items'; });
  await page.reload();
  await expect(page.locator('#items')).toHaveText('4');
  await page.unroute(isItems);
  await page.reload();
  await expect(page.locator('#items')).toHaveText('1,2');
  const endsWithItems = (url: URL) => url.pathname.endsWith('/items');
  await context.route(endsWithItems, (route) => route.fulfill({ json: [6] }));
  await page.reload();
  await expect(page.locator('#items')).toHaveText('6');
  await context.unroute(endsWithItems);
  await page.reload();
  await expect(page.locator('#items')).toHaveText('1,2');
});
"#;

const FRAMES_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test('the frame tree', async ({ page }) => {
  await page.goto('/frames');
  // Right after the navigation, without polling: the snapshot is refreshed by goto().
  expect(page.mainFrame().url()).toMatch(/\/frames$/);
  expect(page.frame('outer')?.url()).toMatch(/\/frame-a$/);
  await expect.poll(() => page.frames().length).toBe(3);
  const inner = page.frame({ url: /\/frame-b$/ })!;
  expect(inner).not.toBeNull();
  expect(inner.parentFrame()!.url()).toMatch(/\/frame-a$/);
  expect(inner.parentFrame()!.parentFrame()).toBe(page.mainFrame());
  expect(page.frame('outer')!.url()).toMatch(/\/frame-a$/);
  expect(await page.frame({ name: 'outer' })!.title()).toBe('Frame A');
  expect(page.mainFrame().childFrames()).toHaveLength(1);
  await expect(inner.locator('figcaption')).toHaveText('Chart');
});
"#;

const VIEWPORT_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test('page.viewportSize', async ({ page }) => {
  await page.setViewportSize({ width: 800, height: 600 });
  expect(page.viewportSize()).toEqual({ width: 800, height: 600 });
});

// No `viewport` in the config: the daemon still emulates its 1280x800 default, so that is the
// size there is to report (Playwright returns `null` only when emulation is off).
test('without a configured viewport, the emulated size', async ({ page }) => {
  await page.goto('/');
  expect(page.viewportSize()).toEqual({ width: 1280, height: 800 });
  expect(await page.evaluate(() => [innerWidth, innerHeight])).toEqual([1280, 800]);
});

test("pages opened later take their opener's viewport", async ({ page, context }) => {
  await page.goto('/');
  await page.setViewportSize({ width: 700, height: 500 });
  const tab = await context.newPage();
  expect(tab.viewportSize()).toEqual({ width: 700, height: 500 });
  await tab.goto('/');
  expect(await tab.evaluate(() => [innerWidth, innerHeight])).toEqual([700, 500]);

  await page.setViewportSize({ width: 600, height: 400 });
  await page.evaluate(() => {
    const a = document.createElement('a');
    a.id = 'pop';
    a.href = '/';
    a.target = '_blank';
    a.textContent = 'pop';
    document.body.append(a);
  });
  const [popup] = await Promise.all([page.waitForEvent('popup'), page.locator('#pop').click()]);
  await popup.waitForLoadState();
  expect(popup.viewportSize()).toEqual({ width: 600, height: 400 });
  expect(await popup.evaluate(() => [innerWidth, innerHeight])).toEqual([600, 400]);
  expect(tab.viewportSize()).toEqual({ width: 700, height: 500 });
});

test('browser.newContext({ viewport })', async ({ browser }) => {
  const context = await browser.newContext({ viewport: { width: 500, height: 700 } });
  const page = await context.newPage();
  expect(page.viewportSize()).toEqual({ width: 500, height: 700 });
  await page.goto('/');
  expect(await page.evaluate(() => [innerWidth, innerHeight])).toEqual([500, 700]);
  await context.close();
});

test.describe('configured viewport', () => {
  test.use({ viewport: { width: 640, height: 480 } });
  test('is reported before any setViewportSize', async ({ page }) => {
    await page.goto('/');
    expect(page.viewportSize()).toEqual({ width: 640, height: 480 });
    expect(await page.evaluate(() => [innerWidth, innerHeight])).toEqual([640, 480]);
  });
});
"#;

#[test]
fn test_v035_runner_features() {
    let base = start_server();
    let env = RunnerEnv::new("runner", &base);
    env.write("tests/runner.spec.ts", RUNNER_SPEC);
    let report = env.test_json(&["tests/runner.spec.ts"]);
    assert_statuses(
        &report,
        &[
            ("s1 passes", "passed"),
            ("s2 fails", "failed"),
            ("s3 is skipped after a failure", "skipped"),
            ("b1 fails with the hook", "failed"),
            ("b2 is skipped", "skipped"),
            ("c1 fails with the hook", "failed"),
            ("c2 is skipped", "skipped"),
            ("r1 passes on its retry", "passed"),
            ("details, attachments and worker indexes", "passed"),
            ("workerInfo and worker fixtures in beforeAll", "passed"),
        ],
    );
}

#[test]
fn test_v035_request_contexts() {
    let base = start_server();
    let env = RunnerEnv::new("request", &base);
    env.write("tests/request.spec.ts", REQUEST_SPEC);
    let report = env.test_json(&["tests/request.spec.ts"]);
    assert_statuses(
        &report,
        &passed(&[
            "request fixture: storageState cookies and Set-Cookie across redirects",
            "page.request and context.request share the browser cookies",
            "playwright.request.newContext inherits use options; dispose",
            "API responses, form and multipart bodies, failOnStatusCode",
            "cookie deletions reach the jar and the browser context",
            "redirects: 303 turns a POST into a GET, maxRedirects, params",
        ]),
    );
}

#[test]
fn test_v035_fixtures() {
    let base = start_server();
    let env = RunnerEnv::new("fixtures", &base);
    env.write("tests/fixtures.spec.ts", FIXTURES_SPEC);
    let report = env.test_json(&["tests/fixtures.spec.ts"]);
    assert_statuses(
        &report,
        &[
            ("an overridden extraHTTPHeaders reaches the page and the request fixture", "passed"),
            ("browser.newContext is isolated and inherits use", "passed"),
            ("first step opens the page", "passed"),
            ("second step sees the same page", "passed"),
            ("fails the test that needs it", "failed"),
            ("the next test still runs", "passed"),
        ],
    );
}

#[test]
fn test_v035_clock() {
    let base = start_server();
    let env = RunnerEnv::new("clock", &base);
    env.write("tests/clock.spec.ts", CLOCK_SPEC);
    let report = env.test_json(&["tests/clock.spec.ts"]);
    assert_statuses(
        &report,
        &passed(&[
            "clock.setFixedTime",
            "clock.install, pauseAt and runFor drive timers while actions keep working",
        ]),
    );
}

#[test]
fn test_v035_routes() {
    let base = start_server();
    let env = RunnerEnv::new("routes", &base);
    env.write("tests/routes.spec.ts", ROUTE_SPEC);
    let report = env.test_json(&["tests/routes.spec.ts"]);
    assert_statuses(
        &report,
        &passed(&[
            "route.fetch and fulfill with a response and json",
            "a handler may fulfill after it returns",
            "route.fallback and unroute by handler",
            "context.route covers pages opened later; abort codes",
            "route and unroute accept a URL predicate",
        ]),
    );
}

#[test]
fn test_v035_frames() {
    let base = start_server();
    let env = RunnerEnv::new("frames", &base);
    env.write("tests/frames.spec.ts", FRAMES_SPEC);
    let report = env.test_json(&["tests/frames.spec.ts"]);
    assert_statuses(&report, &passed(&["the frame tree"]));
}

const INDEX_SPEC: &str = r#"import fs from 'node:fs';
import path from 'node:path';
import { test } from '@crewkit/playright';

test('records its worker indexes', async ({}, testInfo) => {
  const out = path.join(process.cwd(), 'indexes');
  fs.mkdirSync(out, { recursive: true });
  fs.writeFileSync(
    path.join(out, `${testInfo.project.name}-${path.basename(testInfo.file)}.json`),
    JSON.stringify({ w: testInfo.workerIndex, p: testInfo.parallelIndex, env: process.env.TEST_WORKER_INDEX })
  );
});
"#;

/// Two files, two workers per project: every worker has its own `workerIndex`, and the
/// `parallelIndex` of each project's workers is 0 and 1.
#[test]
fn test_v035_worker_indexes() {
    let base = start_server();
    let env = RunnerEnv::new("indexes", &base);
    env.write("tests/a.spec.ts", INDEX_SPEC);
    env.write("tests/b.spec.ts", INDEX_SPEC);
    let report = env.test_json(&["--workers", "2"]);
    assert_eq!(report["stats"]["passed"], 2 * PROJECTS.len(), "{report:#}");
    let mut worker_indexes = std::collections::BTreeSet::new();
    for project in PROJECTS {
        let mut parallel = std::collections::BTreeSet::new();
        for file in ["a.spec.ts", "b.spec.ts"] {
            let raw = std::fs::read_to_string(env.project_dir.join(format!("indexes/{project}-{file}.json")))
                .expect("index file");
            let v: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(v["env"], v["w"].to_string(), "{raw}");
            worker_indexes.insert(v["w"].as_u64().unwrap());
            parallel.insert(v["p"].as_u64().unwrap());
        }
        assert_eq!(parallel.into_iter().collect::<Vec<_>>(), vec![0, 1], "{project}");
    }
    assert_eq!(worker_indexes.len(), 2 * PROJECTS.len(), "{worker_indexes:?}");
}

const VISUAL_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test('matches the kept baseline', async ({ page }) => {
  await page.goto('/ns-page');
  await expect(page.locator('#ns')).toHaveScreenshot('ns.png');
});
"#;

/// A migrated suite keeps Playwright's PNG baselines (`<spec>-snapshots/<name>-<project>-<platform>.png`):
/// they are compared while PlayRight has no baseline of its own, and never overwritten.
#[test]
fn test_v035_playwright_png_baselines() {
    let base = start_server();
    let env = RunnerEnv::new("pngbase", &base);
    env.write("tests/visual.spec.ts", VISUAL_SPEC);
    let platform = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let created = env.test_json(&["--update-snapshots"]);
    assert_eq!(created["stats"]["passed"], PROJECTS.len(), "{created:#}");
    let ours = env.project_dir.join("tests/__screenshots__/visual.spec.ts");
    let theirs = env.project_dir.join("tests/visual.spec.ts-snapshots");
    std::fs::create_dir_all(&theirs).unwrap();
    for project in PROJECTS {
        let webp = ours.join(format!("{project}-ns.webp"));
        let img = image::open(&webp).expect("baseline written by --update-snapshots");
        img.save(theirs.join(format!("ns-{project}-{platform}.png"))).unwrap();
        std::fs::remove_file(&webp).unwrap();
    }

    let report = env.test_json(&[]);
    assert_eq!(report["stats"]["passed"], PROJECTS.len(), "{report:#}");
    assert!(!ours.join("chromium-ns.webp").exists(), "a Playwright baseline must not trigger a PlayRight write");

    // A different Playwright baseline fails the comparison, still without writing ours.
    for project in PROJECTS {
        let png = theirs.join(format!("ns-{project}-{platform}.png"));
        let mut img = image::open(&png).unwrap().to_rgba8();
        for p in img.pixels_mut() {
            p.0 = [255 - p.0[0], 255 - p.0[1], 255 - p.0[2], 255];
        }
        img.save(&png).unwrap();
    }
    let report = env.test_json(&[]);
    assert_eq!(report["stats"]["failed"], PROJECTS.len(), "{report:#}");
    assert!(!ours.join("chromium-ns.webp").exists());
}

const SECRETS_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test.use({ extraHTTPHeaders: { authorization: 'Bearer header-secret-55' } });

test('a failed login', async ({ page }) => {
  await page.goto('/echo');
  await page.evaluate(() =>
    fetch('/login-fail', { method: 'POST', body: 'user=a&password=post-secret-33' }).then((r) => r.text())
  );
  await page.waitForTimeout(500);
  expect(1).toBe(2);
});
"#;

/// Failure windows and reports carry the failing requests (method, URL, status) but never their
/// headers or post data: a failed login must not put a password, a session cookie or an
/// `Authorization` token into results, stdout or the agent reporter.
#[test]
fn test_v035_reports_hold_no_request_secrets() {
    let base = start_server();
    let env = RunnerEnv::new("secrets", &base);
    env.write("tests/secrets.spec.ts", SECRETS_SPEC);
    let json_out = env.run(&["test", "--project", "chromium", "--json"]);
    let agent_out = env.run(&["test", "--project", "chromium", "--reporter", "agent"]);
    let json_reporter_out = env.run(&["test", "--project", "chromium", "--reporter", "json"]);
    let mut haystack = format!(
        "{}\n{}\n{}",
        RunnerEnv::text(&json_out),
        RunnerEnv::text(&agent_out),
        RunnerEnv::text(&json_reporter_out)
    );
    assert!(haystack.contains("/login-fail"), "the failing request is still reported: {haystack}");
    let mut stack = vec![env.project_dir.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                if !path.ends_with("node_modules") {
                    stack.push(path);
                }
            } else if let Ok(text) = std::fs::read_to_string(&path) {
                if !path.ends_with("secrets.spec.ts") {
                    haystack.push_str(&text);
                }
            }
        }
    }
    for secret in ["post-secret-33", "cookie-secret-77", "header-secret-55"] {
        assert!(!haystack.contains(secret), "{secret} leaked into the run output or files");
    }
}

/// Issue #13: `page.viewportSize()` reports the size the engine emulates.
#[test]
fn test_v035_viewport_size() {
    let base = start_server();
    let env = RunnerEnv::new("viewport", &base);
    env.write("tests/viewport.spec.ts", VIEWPORT_SPEC);
    let report = env.test_json(&["tests/viewport.spec.ts"]);
    assert_statuses(
        &report,
        &passed(&[
            "page.viewportSize",
            "without a configured viewport, the emulated size",
            "pages opened later take their opener's viewport",
            "browser.newContext({ viewport })",
            "is reported before any setViewportSize",
        ]),
    );
}

const DEFAULT_VIEWPORT_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test('the daemon default viewport', async ({ page }) => {
  await page.goto('/');
  expect(page.viewportSize()).toEqual({ width: 1024, height: 640 });
  expect(await page.evaluate(() => [innerWidth, innerHeight])).toEqual([1024, 640]);
});
"#;

/// Issue #13: with no `viewport` in the config, `page.viewportSize()` reports the daemon's
/// `default_viewport` from `config.toml`, not a size the SDK assumes.
#[test]
fn test_v035_viewport_size_daemon_default() {
    let base = start_server();
    let env = RunnerEnv::new("vp-dflt", &base);
    std::fs::write(
        env.runtime_dir.join("config.toml"),
        "[engines.chromium]\ndefault_viewport = { width = 1024, height = 640 }\n",
    )
    .unwrap();
    env.write("tests/default.spec.ts", DEFAULT_VIEWPORT_SPEC);
    let report = env.test_json(&["tests/default.spec.ts"]);
    assert_statuses(&report, &passed(&["the daemon default viewport"]));
}

const ANNOTATIONS_SPEC: &str = r#"import { expect, test } from '@crewkit/playright';

test('b1 passes', async () => {
  expect(1).toBe(1);
});

test('b2 fails', async () => {
  expect(2).toBe(3);
});
"#;

/// The `github` reporter prints an `::error` workflow command per failure (as
/// Playwright's does), on top of the per-test list, with paths relative to `GITHUB_WORKSPACE`.
#[test]
fn test_v035_github_reporter_annotations() {
    let env = RunnerEnv::new("github", "http://127.0.0.1:9");
    env.write("crash-specs/b.spec.ts", ANNOTATIONS_SPEC);
    let config = |name: &str, reporter: &str| {
        env.write(
            name,
            &format!(
                "import {{ defineConfig }} from '@crewkit/playright';\n\
                 export default defineConfig({{\n  testDir: './crash-specs',\n  testMatch: /b\\.spec\\.ts$/,\n  \
                 workers: 1,\n  reporter: {reporter},\n  use: {{ engine: 'chromium' }},\n}});\n"
            ),
        );
    };
    config("annotations.config.ts", "[['github']]");
    config("annotations-json.config.ts", "[['github'], ['json']]");
    let run = |args: &[&str]| {
        env.command(args)
            .env("CI", "1")
            .env("GITHUB_ACTIONS", "true")
            .env("GITHUB_WORKSPACE", &env.project_dir)
            .output()
            .expect("failed to execute playright")
    };
    let expected = "::error file=crash-specs/b.spec.ts,line=8,col=13,\
                    title=[chromium] › crash-specs/b.spec.ts%3A7 › b2 fails::";

    let out = run(&["test", "--config", "annotations.config.ts"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{}", RunnerEnv::text(&out));
    assert!(stdout.contains("PASS  b1 passes"), "the test list is still printed:\n{}", RunnerEnv::text(&out));
    let annotations: Vec<&str> = stdout.lines().filter(|l| l.starts_with("::")).collect();
    assert_eq!(annotations.len(), 1, "one annotation per failure:\n{stdout}");
    assert!(annotations[0].starts_with(expected), "{}", annotations[0]);
    assert!(
        annotations[0].contains("toBe(expected)") && !annotations[0].contains('\x1b'),
        "{}",
        annotations[0]
    );

    // `--reporter github` takes the same path.
    let out = run(&["test", "--config", "annotations.config.ts", "--reporter", "github"]);
    assert!(
        String::from_utf8_lossy(&out.stdout).lines().any(|l| l.starts_with(expected)),
        "{}",
        RunnerEnv::text(&out)
    );

    // Next to a JSON report, the annotations go to stderr so stdout stays parseable.
    let out = run(&["test", "--config", "annotations-json.config.ts"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.lines().any(|l| l.starts_with("::")), "stdout holds the JSON report:\n{stdout}");
    assert!(
        String::from_utf8_lossy(&out.stderr).lines().any(|l| l.starts_with(expected)),
        "{}",
        RunnerEnv::text(&out)
    );
    let start = stdout.find("{\n  \"stats\"").expect("JSON report on stdout");
    let report: Value = serde_json::from_str(&stdout[start..]).expect("valid JSON report");
    assert_eq!(report["stats"]["failed"], 1);
}

#[test]
fn test_testid_attribute_config_and_selectors() {
    let base = start_server();
    let env = RunnerEnv::new("testid-attr", &base);
    let projects: String = PROJECTS
        .iter()
        .map(|e| format!("    {{ name: '{e}', use: {{ engine: '{e}' }} }},\n"))
        .collect();
    env.write(
        "playright.config.ts",
        &format!(
            "import {{ defineConfig }} from '@crewkit/playright';\n\
             export default defineConfig({{\n  testDir: './tests',\n  use: {{ testIdAttribute: 'data-qa' }},\n  projects: [\n{projects}  ],\n}});\n"
        ),
    );
    env.write(
        "tests/testid.spec.ts",
        &format!(
            r#"import {{ test, expect, selectors }} from '@crewkit/playright';
const B = '{base}';

const HTML = `
  <button data-qa="qa-btn">QA Button</button>
  <button data-testid="default-btn">Default Button</button>
  <button data-cy="cy-btn">Cypress Button</button>
  <button data-custom="custom-btn">Custom Button</button>
  <iframe id="fr" srcdoc="<span data-qa='in-frame'>Frame QA</span>"></iframe>
`;
const load = async (page: any) => {{
  await page.goto(B + '/blank');
  await page.evaluate((h: string) => {{ document.body.innerHTML = h; }}, HTML);
}};

test('config use.testIdAttribute is honoured by getByTestId including iframes', async ({{ page }}) => {{
  await load(page);
  await expect(page.getByTestId('qa-btn')).toHaveText('QA Button');
  await expect(page.getByTestId('default-btn')).toHaveCount(0);
  await expect(page.frameLocator('#fr').getByTestId('in-frame')).toHaveText('Frame QA');
}});

test.describe('scoped test.use override', () => {{
  test.use({{ testIdAttribute: 'data-cy' }});
  test('test.use overrides config testIdAttribute', async ({{ page }}) => {{
    await load(page);
    await expect(page.getByTestId('cy-btn')).toHaveText('Cypress Button');
    await expect(page.getByTestId('qa-btn')).toHaveCount(0);
  }});
}});

test('selectors.setTestIdAttribute and playwright.selectors update dynamically and restore', async ({{ page, playwright }}) => {{
  await load(page);
  selectors.setTestIdAttribute('data-custom');
  await expect(page.getByTestId('custom-btn')).toHaveText('Custom Button');
  playwright.selectors.setTestIdAttribute('data-testid');
  await expect(page.getByTestId('default-btn')).toHaveText('Default Button');
}});

test('previous test dynamic setTestIdAttribute does not leak', async ({{ page }}) => {{
  await load(page);
  await expect(page.getByTestId('qa-btn')).toHaveText('QA Button');
}});
"#
        ),
    );
    let report = env.test_json(&["tests/testid.spec.ts", "--workers", "1"]);
    assert_statuses(
        &report,
        &passed(&[
            "config use.testIdAttribute is honoured by getByTestId including iframes",
            "test.use overrides config testIdAttribute",
            "selectors.setTestIdAttribute and playwright.selectors update dynamically and restore",
            "previous test dynamic setTestIdAttribute does not leak",
        ]),
    );
}

/// Issue #39: `use.ignoreHTTPSErrors: true` allows navigating and sending `request` calls to a
/// self-signed HTTPS server on both Chromium and WebKit, while the default (`false`) refuses it.
#[test]
fn test_ignore_https_errors_self_signed() {
    let base = start_server();
    let env = RunnerEnv::new("https-err", &base);
    let cert = env.project_dir.join("cert.pem");
    let key = env.project_dir.join("key.pem");
    let gen = StdCommand::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            key.to_str().unwrap(),
            "-out",
            cert.to_str().unwrap(),
            "-days",
            "1",
            "-subj",
            "/CN=127.0.0.1",
            "-addext",
            "subjectAltName=IP:127.0.0.1",
        ])
        .output()
        .expect("invoke openssl for self-signed test cert");
    assert!(gen.status.success(), "openssl failed: {}", String::from_utf8_lossy(&gen.stderr));

    env.write(
        "tests/https.spec.ts",
        r#"import fs from 'node:fs';
import https from 'node:https';
import path from 'node:path';
import { test, expect } from '@crewkit/playright';

let server: https.Server;
let httpsUrl = '';

test.beforeAll(async () => {
  const dir = path.resolve(process.cwd());
  server = https.createServer(
    {
      key: fs.readFileSync(path.join(dir, 'key.pem')),
      cert: fs.readFileSync(path.join(dir, 'cert.pem')),
    },
    (req, res) => {
      if (req.url === '/api') {
        res.writeHead(200, { 'content-type': 'text/plain' });
        res.end('secure-ok');
        return;
      }
      res.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
      res.end('<!doctype html><h1>Self-Signed OK</h1>');
    }
  );
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const addr = server.address() as { port: number };
  httpsUrl = `https://127.0.0.1:${addr.port}`;
});

test.afterAll(async () => {
  await new Promise<void>((resolve) => server.close(() => resolve()));
});

test('default rejects self-signed HTTPS certificate', async ({ page, request }) => {
  let navFailed = false;
  try {
    await page.goto(httpsUrl);
  } catch {
    navFailed = true;
  }
  expect(navFailed).toBe(true);

  let reqFailed = false;
  try {
    await request.get(httpsUrl + '/api');
  } catch {
    reqFailed = true;
  }
  expect(reqFailed).toBe(true);
});

test.describe('with ignoreHTTPSErrors', () => {
  test.use({ ignoreHTTPSErrors: true });

  test('ignoreHTTPSErrors accepts self-signed HTTPS in page and request', async ({ page, request }) => {
    await page.goto(httpsUrl);
    await expect(page.locator('h1')).toHaveText('Self-Signed OK');
    const fetched = await page.evaluate(() => fetch('/api').then((r) => r.text()));
    expect(fetched).toBe('secure-ok');
    const resp = await request.get(httpsUrl + '/api');
    expect(resp.status()).toBe(200);
    expect(await resp.text()).toBe('secure-ok');
  });
});
"#,
    );

    let report = env.test_json(&["tests/https.spec.ts", "--workers", "1"]);
    assert_statuses(
        &report,
        &passed(&[
            "default rejects self-signed HTTPS certificate",
            "ignoreHTTPSErrors accepts self-signed HTTPS in page and request",
        ]),
    );
}

const CLI_FLAGS_SPEC: &str = r#"import fs from 'node:fs';
import path from 'node:path';
import { test, expect } from '@crewkit/playright';

test('checks timeout and output dir', async ({}, testInfo) => {
  expect(testInfo.timeout).toBe(500);
  const outPath = testInfo.outputPath('marker.txt');
  fs.mkdirSync(path.dirname(outPath), { recursive: true });
  fs.writeFileSync(outPath, 'written');
});

test('slow test hits cli timeout', async () => {
  await new Promise((r) => setTimeout(r, 3000));
});
"#;

/// Issue #64: `playright test` supports `--timeout`, `--output`, and `--headed`.
#[test]
fn test_v035_cli_timeout_output_and_headed_flags() {
    let env = RunnerEnv::new("cliflags", "http://127.0.0.1:9");
    let help = env.run(&["test", "--help"]);
    assert!(help.status.success(), "{}", RunnerEnv::text(&help));
    let help_text = RunnerEnv::text(&help);
    for flag in ["--timeout", "--headed", "--output"] {
        assert!(help_text.contains(flag), "expected {flag} in `playright test --help`:\n{help_text}");
    }

    env.write("tests/flags.spec.ts", CLI_FLAGS_SPEC);
    let report = env.test_json(&[
        "--project",
        "chromium",
        "--timeout",
        "500",
        "--output",
        "custom-artifacts",
        "tests/flags.spec.ts",
    ]);
    assert_eq!(report["stats"]["passed"], 1, "{report:#}");
    assert_eq!(report["stats"]["failed"], 1, "{report:#}");

    let slow = report["tests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["title"] == "slow test hits cli timeout")
        .expect("slow test entry");
    let err = slow["errorMessage"].as_str().unwrap_or("");
    assert!(err.contains("500ms"), "expected 500ms timeout error, got: {err} ({slow:#})");

    let custom_dir = env.project_dir.join("custom-artifacts");
    assert!(custom_dir.is_dir(), "expected custom-artifacts dir to be created");
    let has_marker = std::fs::read_dir(&custom_dir)
        .unwrap()
        .flatten()
        .any(|e| e.path().join("marker.txt").is_file());
    assert!(has_marker, "expected marker.txt inside custom-artifacts");
}

const MAX_FAILURES_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test('fail 1', async () => {
  expect(1).toBe(2);
});

test('fail 2', async () => {
  await new Promise((r) => setTimeout(r, 400));
  expect(1).toBe(3);
});

test('fail 3', async () => {
  await new Promise((r) => setTimeout(r, 400));
  expect(1).toBe(4);
});
"#;

const GLOBAL_TIMEOUT_SPEC: &str = r#"import { test } from '@crewkit/playright';

test('very slow test', async () => {
  await new Promise((r) => setTimeout(r, 6000));
});
"#;

/// Issue #62: `--max-failures` / `-x`, `--global-timeout`, and their config counterparts.
#[test]
fn test_v035_max_failures_and_global_timeout() {
    let env = RunnerEnv::new("maxfail", "http://127.0.0.1:9");
    env.write("tests/fail.spec.ts", MAX_FAILURES_SPEC);
    env.write("tests/slow.spec.ts", GLOBAL_TIMEOUT_SPEC);

    // 1. `-x` stops after 1 failure.
    let out = env.run(&["test", "--project", "chromium", "-x", "--json", "tests/fail.spec.ts"]);
    assert_eq!(out.status.code(), Some(1), "{}", RunnerEnv::text(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Testing stopped early after 1 maximum allowed failures."),
        "expected early-stop notice on stderr:\n{stderr}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let report: Value = serde_json::from_str(&stdout[stdout.find('{').unwrap()..]).unwrap();
    assert_eq!(report["stats"]["failed"], 1, "{report:#}");

    // 2. Config `maxFailures: 2` stops at 2, and `--max-failures 0` disables it so all 3 run.
    env.write(
        "maxfail.config.ts",
        "import { defineConfig } from '@crewkit/playright';\n\
         export default defineConfig({ testDir: './tests', workers: 1, maxFailures: 2, use: { engine: 'chromium' } });\n",
    );
    let out_cfg = env.run(&[
        "test",
        "--config",
        "maxfail.config.ts",
        "--json",
        "tests/fail.spec.ts",
    ]);
    assert_eq!(out_cfg.status.code(), Some(1), "{}", RunnerEnv::text(&out_cfg));
    let s_cfg = String::from_utf8_lossy(&out_cfg.stdout);
    let rep_cfg: Value = serde_json::from_str(&s_cfg[s_cfg.find('{').unwrap()..]).unwrap();
    assert_eq!(rep_cfg["stats"]["failed"], 2, "{rep_cfg:#}");

    let out_zero = env.run(&[
        "test",
        "--config",
        "maxfail.config.ts",
        "--max-failures",
        "0",
        "--json",
        "tests/fail.spec.ts",
    ]);
    assert_eq!(out_zero.status.code(), Some(1), "{}", RunnerEnv::text(&out_zero));
    let s_zero = String::from_utf8_lossy(&out_zero.stdout);
    let rep_zero: Value = serde_json::from_str(&s_zero[s_zero.find('{').unwrap()..]).unwrap();
    assert_eq!(rep_zero["stats"]["failed"], 3, "{rep_zero:#}");

    // 3. `--global-timeout 800` aborts a 6s test quickly.
    let t0 = std::time::Instant::now();
    let out_gt = env.run(&[
        "test",
        "--project",
        "chromium",
        "--global-timeout",
        "800",
        "tests/slow.spec.ts",
    ]);
    let elapsed = t0.elapsed();
    assert_eq!(out_gt.status.code(), Some(1), "{}", RunnerEnv::text(&out_gt));
    assert!(elapsed < std::time::Duration::from_secs(4), "global timeout took too long: {elapsed:?}");
    let gt_stderr = String::from_utf8_lossy(&out_gt.stderr);
    assert!(
        gt_stderr.contains("Timed out waiting 800ms for the entire test run"),
        "expected global timeout notice on stderr:\n{gt_stderr}"
    );
}

const SELECTION_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test('alpha @fast', async () => {
  expect(1).toBe(1);
});

test('beta @slow', async () => {
  expect(1).toBe(1);
});
"#;

const FLAKY_AND_LAST_FAILED_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test('stable pass', async () => {
  expect(1).toBe(1);
});

test('flaky once', async ({}, testInfo) => {
  if (testInfo.retry === 0) {
    expect(1).toBe(2);
  }
});
"#;

/// Issue #63: `--grep-invert`, `grepInvert`, `--list`, `--pass-with-no-tests`,
/// `--fail-on-flaky-tests`, `--last-failed`, and `--only-changed`.
#[test]
fn test_v035_selection_and_lifecycle_flags() {
    let env = RunnerEnv::new("select", "http://127.0.0.1:9");
    env.write("tests/sel.spec.ts", SELECTION_SPEC);

    // 1. `--grep-invert` excludes matching tests.
    let rep = env.test_json(&["--project", "chromium", "--grep-invert", "@slow", "tests/sel.spec.ts"]);
    assert_eq!(rep["stats"]["passed"], 1, "{rep:#}");
    assert_eq!(rep["tests"][0]["title"], "alpha @fast");

    // 2. Config `grepInvert` excludes matching tests.
    env.write(
        "invert.config.ts",
        "import { defineConfig } from '@crewkit/playright';\n\
         export default defineConfig({ testDir: './tests', grepInvert: /@fast/, use: { engine: 'chromium' } });\n",
    );
    let out_inv = env.run(&["test", "--config", "invert.config.ts", "--json", "tests/sel.spec.ts"]);
    assert!(out_inv.status.success(), "{}", RunnerEnv::text(&out_inv));
    let s_inv = String::from_utf8_lossy(&out_inv.stdout);
    let rep_inv: Value = serde_json::from_str(&s_inv[s_inv.find('{').unwrap()..]).unwrap();
    assert_eq!(rep_inv["stats"]["passed"], 1, "{rep_inv:#}");
    assert_eq!(rep_inv["tests"][0]["title"], "beta @slow");

    // 3. `--list` lists tests without running them (text and --json).
    let out_list = env.run(&["test", "--project", "chromium", "--list", "tests/sel.spec.ts"]);
    assert!(out_list.status.success(), "{}", RunnerEnv::text(&out_list));
    let list_text = String::from_utf8_lossy(&out_list.stdout);
    assert!(list_text.contains("alpha @fast") && list_text.contains("beta @slow"), "{list_text}");
    assert!(list_text.contains("Total: 2 tests in 1 file"), "{list_text}");

    let out_list_json = env.run(&[
        "test",
        "--project",
        "chromium",
        "--list",
        "--grep-invert",
        "@slow",
        "--json",
        "tests/sel.spec.ts",
    ]);
    assert!(out_list_json.status.success(), "{}", RunnerEnv::text(&out_list_json));
    let listed: Value = serde_json::from_slice(&out_list_json.stdout).unwrap();
    assert_eq!(listed["total"], 1, "{listed:#}");
    assert_eq!(listed["tests"][0]["title"], "alpha @fast");

    // 4. `--pass-with-no-tests` on an empty directory.
    std::fs::create_dir_all(env.project_dir.join("empty-specs")).unwrap();
    let out_empty_fail = env.run(&["test", "--project", "chromium", "empty-specs"]);
    assert_eq!(out_empty_fail.status.code(), Some(1), "{}", RunnerEnv::text(&out_empty_fail));
    let out_empty_ok = env.run(&["test", "--project", "chromium", "--pass-with-no-tests", "empty-specs"]);
    assert!(out_empty_ok.status.success(), "{}", RunnerEnv::text(&out_empty_ok));

    // 5. `--fail-on-flaky-tests` and `--last-failed`.
    env.write("tests/flaky.spec.ts", FLAKY_AND_LAST_FAILED_SPEC);
    let out_fail = env.run(&["test", "--project", "chromium", "--json", "tests/flaky.spec.ts"]);
    assert_eq!(out_fail.status.code(), Some(1), "{}", RunnerEnv::text(&out_fail));

    // `--last-failed` re-runs only `flaky once`, not `stable pass`.
    let out_lf = env.run(&[
        "test",
        "--project",
        "chromium",
        "--last-failed",
        "--retries",
        "1",
        "--json",
    ]);
    assert!(out_lf.status.success(), "{}", RunnerEnv::text(&out_lf));
    let s_lf = String::from_utf8_lossy(&out_lf.stdout);
    let rep_lf: Value = serde_json::from_str(&s_lf[s_lf.find('{').unwrap()..]).unwrap();
    assert_eq!(rep_lf["stats"]["passed"], 1, "{rep_lf:#}");
    assert_eq!(rep_lf["tests"][0]["title"], "flaky once");

    // `--fail-on-flaky-tests` exits 1 when `flaky once` passes on retry 1.
    let out_flaky = env.run(&[
        "test",
        "--project",
        "chromium",
        "--retries",
        "1",
        "--fail-on-flaky-tests",
        "tests/flaky.spec.ts",
    ]);
    assert_eq!(out_flaky.status.code(), Some(1), "{}", RunnerEnv::text(&out_flaky));
    assert!(
        String::from_utf8_lossy(&out_flaky.stderr).contains("flaky"),
        "{}",
        RunnerEnv::text(&out_flaky)
    );

    // 6. `--only-changed`: initialize git repo, commit both specs, touch only `tests/sel.spec.ts`.
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&env.project_dir)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    };
    git(&["init", "-q"]);
    git(&["add", "tests/sel.spec.ts", "tests/flaky.spec.ts"]);
    git(&["commit", "-q", "-m", "initial"]);

    // Modify only `tests/sel.spec.ts`.
    env.write("tests/sel.spec.ts", &format!("{SELECTION_SPEC}\n// touched\n"));
    let out_oc = env.run(&["test", "--project", "chromium", "--only-changed", "--list", "--json"]);
    assert!(out_oc.status.success(), "{}", RunnerEnv::text(&out_oc));
    let oc: Value = serde_json::from_slice(&out_oc.stdout).unwrap();
    assert_eq!(oc["total"], 2, "expected only sel.spec.ts (2 tests): {oc:#}");
    for t in oc["tests"].as_array().unwrap() {
        assert!(t["file"].as_str().unwrap().ends_with("sel.spec.ts"), "{t:#}");
    }
}

const KEYBOARD_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test('keyboard down, up, and insertText', async ({ page }) => {
  await page.goto('/');
  await page.evaluate(() => {
    document.body.innerHTML = '<input id="in" type="text" />';
    const el = document.getElementById('in') as HTMLInputElement;
    (window as any).__events = [];
    el.addEventListener('keydown', (e) => (window as any).__events.push(`down:${e.key}:${e.shiftKey}`));
    el.addEventListener('keyup', (e) => (window as any).__events.push(`up:${e.key}:${e.shiftKey}`));
    el.focus();
  });

  await page.keyboard.down('Shift');
  await page.keyboard.press('a');
  await page.keyboard.up('Shift');
  await page.keyboard.down('b');
  await page.keyboard.up('b');

  await expect(page.locator('#in')).toHaveValue('Ab');
  const events: string[] = await page.evaluate(() => (window as any).__events);
  expect(events.some((e) => e === 'down:A:true' || e === 'down:a:true')).toBe(true);
  expect(events).toContain('down:b:false');
  expect(events).toContain('up:b:false');

  await page.evaluate(() => { (window as any).__events = []; });
  await page.keyboard.insertText(' café 🚀');
  await expect(page.locator('#in')).toHaveValue('Ab café 🚀');
  const afterInsert: string[] = await page.evaluate(() => (window as any).__events);
  expect(afterInsert).toEqual([]);
});
"#;

/// Issue #41: `keyboard.down()`, `keyboard.up()`, and `keyboard.insertText()` on Chromium & WebKit.
#[test]
fn test_v035_keyboard_down_up_insert_text() {
    let base = start_server();
    let env = RunnerEnv::new("kbd41", &base);
    env.write("tests/kbd.spec.ts", KEYBOARD_SPEC);
    let report = env.test_json(&["tests/kbd.spec.ts"]);
    assert_statuses(&report, &passed(&["keyboard down, up, and insertText"]));
}

const KEYBOARD_MOUSE_MODIFIERS_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test('keyboard.press of a held modifier releases it', async ({ page }) => {
  await page.goto('/');
  await page.evaluate(() => {
    document.body.innerHTML = '<button id="t" style="position:fixed;left:40px;top:40px;width:120px;height:60px;">b</button>';
    const w = window as any;
    w.__clicks = [];
    document.getElementById('t')!.addEventListener('click', (e) => w.__clicks.push(e.shiftKey));
  });
  await page.keyboard.down('Shift');
  await page.keyboard.press('Shift');
  await page.mouse.click(100, 70);
  await expect.poll(() => page.evaluate(() => (window as any).__clicks)).toEqual([false]);
});

const setup = async (page: any) => {
  await page.goto('/');
  await page.evaluate(() => {
    document.body.innerHTML = '<button id="t" style="position:fixed;left:40px;top:40px;width:120px;height:60px;">b</button>';
    const w = window as any;
    w.__clicks = [];
    w.__shiftUps = 0;
    document.getElementById('t')!.addEventListener('click', (e) => w.__clicks.push(e.shiftKey));
    document.addEventListener('keyup', (e) => { if (e.key === 'Shift') w.__shiftUps++; }, true);
  });
};
const clicks = (page: any): Promise<boolean[]> => page.evaluate(() => (window as any).__clicks);
const shiftUps = (page: any): Promise<number> => page.evaluate(() => (window as any).__shiftUps);

test('keyboard-held Shift reaches mouse.click', async ({ page }) => {
  await setup(page);
  await page.keyboard.down('Shift');
  await page.mouse.click(100, 70);
  await page.keyboard.up('Shift');
  await page.mouse.click(100, 70);
  await expect.poll(() => clicks(page)).toEqual([true, false]);
});

test('keyboard-held Shift reaches locator.click', async ({ page }) => {
  await setup(page);
  await page.keyboard.down('Shift');
  await page.locator('#t').click();
  await page.keyboard.up('Shift');
  await page.locator('#t').click();
  await expect.poll(() => clicks(page)).toEqual([true, false]);
});

test('click({modifiers}) does not release a Shift the keyboard holds', async ({ page }) => {
  await setup(page);
  await page.keyboard.down('Shift');
  await page.locator('#t').click({ modifiers: ['Shift'] });
  expect(await shiftUps(page)).toBe(0);
  await page.locator('#t').click();
  expect(await shiftUps(page)).toBe(0);
  await page.keyboard.up('Shift');
  expect(await shiftUps(page)).toBe(1);
  await expect.poll(() => clicks(page)).toEqual([true, true]);
});
"#;

/// Review R-41-1: `keyboard.down()` and the mouse share one set of held modifiers.
#[test]
fn test_v035_keyboard_modifiers_reach_mouse() {
    let base = start_server();
    let env = RunnerEnv::new("kbdmod41", &base);
    env.write("tests/kbdmod.spec.ts", KEYBOARD_MOUSE_MODIFIERS_SPEC);
    let report = env.test_json(&["tests/kbdmod.spec.ts"]);
    assert_statuses(
        &report,
        &passed(&[
            "keyboard.press of a held modifier releases it",
            "keyboard-held Shift reaches mouse.click",
            "keyboard-held Shift reaches locator.click",
            "click({modifiers}) does not release a Shift the keyboard holds",
        ]),
    );
}

const MOUSE_DBLCLICK_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test('mouse.dblclick fires dblclick with and without delay', async ({ page }) => {
  await page.goto('/');
  await page.evaluate(() => {
    document.body.innerHTML = '<button id="target" style="position:fixed;left:40px;top:40px;width:120px;height:60px;">dbl</button>';
    const el = document.getElementById('target')!;
    (window as any).__dbl = 0;
    (window as any).__clicks = 0;
    el.addEventListener('click', () => { (window as any).__clicks++; });
    el.addEventListener('dblclick', () => { (window as any).__dbl++; });
  });

  await page.mouse.dblclick(100, 70);
  await expect.poll(() => page.evaluate(() => (window as any).__dbl)).toBe(1);
  expect(await page.evaluate(() => (window as any).__clicks)).toBe(2);

  await page.mouse.dblclick(100, 70, { delay: 20 });
  await expect.poll(() => page.evaluate(() => (window as any).__dbl)).toBe(2);
});
"#;

/// Issue #42: `mouse.dblclick(x, y, options?)` on Chromium & WebKit.
#[test]
fn test_v035_mouse_dblclick() {
    let base = start_server();
    let env = RunnerEnv::new("dblclk", &base);
    env.write("tests/dblclick.spec.ts", MOUSE_DBLCLICK_SPEC);
    let report = env.test_json(&["tests/dblclick.spec.ts"]);
    assert_statuses(&report, &passed(&["mouse.dblclick fires dblclick with and without delay"]));
}

const NETWORK_EVENTS_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test('page.on request, response, requestfinished, requestfailed', async ({ page }) => {
  await page.goto('/items-page');

  const requests: string[] = [];
  const responses: Array<{ url: string; status: number }> = [];
  const finished: string[] = [];
  const failed: Array<{ url: string; err: string | undefined }> = [];

  const onReq = (r: { url(): string; method(): string }) => requests.push(`${r.method()} ${r.url()}`);
  page.on('request', onReq);
  page.on('response', (res) => responses.push({ url: res.url(), status: res.status() }));
  page.on('requestfinished', (r) => finished.push(r.url()));
  page.on('requestfailed', (r) => failed.push({ url: r.url(), err: r.failure()?.errorText }));

  await page.evaluate(() => fetch('/api/items').then((r) => r.text()));
  await expect.poll(() => responses.some((r) => r.url.endsWith('/api/items') && r.status === 200)).toBe(true);
  expect(requests.some((r) => r.includes('GET') && r.endsWith('/api/items'))).toBe(true);
  expect(finished.some((u) => u.endsWith('/api/items'))).toBe(true);

  await page.route('**/api/abort-me', (route) => route.abort('internetdisconnected'));
  await page.evaluate(() => fetch('/api/abort-me').catch(() => {}));
  await expect.poll(() => failed.some((f) => f.url.endsWith('/api/abort-me'))).toBe(true);
  const failedEntry = failed.find((f) => f.url.endsWith('/api/abort-me'))!;
  expect(failedEntry.err).toBeTruthy();

  // `off` stops delivering to the removed listener.
  page.off('request', onReq);
  const countBefore = requests.length;
  const resPromise = page.waitForEvent('response');
  await page.evaluate(() => fetch('/api/items').then((r) => r.text()));
  const waited = await resPromise;
  expect(waited.status()).toBe(200);
  expect(requests.length).toBe(countBefore);
});
"#;

/// Issue #43: `page.on('request' | 'response' | 'requestfinished' | 'requestfailed')` on Chromium & WebKit.
#[test]
fn test_v035_page_network_events() {
    let base = start_server();
    let env = RunnerEnv::new("netev43", &base);
    env.write("tests/net-events.spec.ts", NETWORK_EVENTS_SPEC);
    let report = env.test_json(&["tests/net-events.spec.ts"]);
    assert_statuses(
        &report,
        &passed(&["page.on request, response, requestfinished, requestfailed"]),
    );
}

const REQUEST_START_EVENTS_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test('request event fires on request-start before response arrives', async ({ page }) => {
  await page.goto('/items-page');

  // 1. Hanging fetch: waitForEvent('request') resolves well before the 15s hang.
  const hangReqPromise = page.waitForEvent('request', { timeout: 3000 });
  await page.evaluate(() => {
    void fetch('/api/hang?kind=fetch').catch(() => {});
  });
  const hangReq = await hangReqPromise;
  expect(hangReq.url()).toContain('/api/hang?kind=fetch');
  expect(hangReq.method()).toBe('GET');

  // 2. Hanging XHR: waitForRequest also resolves on request-start.
  const hangXhrPromise = page.waitForRequest('**/api/hang?kind=xhr', { timeout: 3000 });
  await page.evaluate(() => {
    const x = new XMLHttpRequest();
    x.open('POST', '/api/hang?kind=xhr');
    x.send('ping');
  });
  const hangXhr = await hangXhrPromise;
  expect(hangXhr.method()).toBe('POST');
  expect(hangXhr.postData()).toBe('ping');

  // 3. Slow endpoint (800ms): request fires strictly before response arrives.
  const order: string[] = [];
  let reqAt = 0;
  let resAt = 0;
  let sawResponseAtReqTime = false;
  page.on('request', (r) => {
    if (r.url().includes('/api/slow')) {
      reqAt = Date.now();
      sawResponseAtReqTime = order.includes('response');
      order.push('request');
    }
  });
  page.on('response', (res) => {
    if (res.url().includes('/api/slow')) {
      resAt = Date.now();
      order.push('response');
    }
  });
  page.on('requestfinished', (r) => {
    if (r.url().includes('/api/slow')) {
      order.push('requestfinished');
    }
  });

  await page.evaluate(() => {
    void fetch('/api/slow').then((r) => r.text()).catch(() => {});
  });
  await expect.poll(() => order.includes('request'), { timeout: 3000 }).toBe(true);
  expect(sawResponseAtReqTime).toBe(false);
  expect(order).toEqual(['request']);

  await expect.poll(() => order.includes('requestfinished'), { timeout: 5000 }).toBe(true);
  expect(order).toEqual(['request', 'response', 'requestfinished']);
  expect(resAt - reqAt).toBeGreaterThanOrEqual(400);
});
"#;

/// Issue #113: `page.on('request')` and `waitForEvent('request')` fire on request-start on Chromium & WebKit.
#[test]
fn test_v035_request_event_fires_before_response() {
    let base = start_server();
    let env = RunnerEnv::new("reqstart113", &base);
    env.write("tests/req-start.spec.ts", REQUEST_START_EVENTS_SPEC);
    let report = env.test_json(&["tests/req-start.spec.ts"]);
    assert_statuses(
        &report,
        &passed(&["request event fires on request-start before response arrives"]),
    );
}
