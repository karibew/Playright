//! v0.3.6 performance regressions, on every engine of the host.
//!
//! 1. A click whose page sends a `fetch` and then navigates away without reading the response
//!    (a sign-in form) returns as soon as the new page settled. Chromium never reports the end
//!    of such a request, and 0.3.5 waited for it until the action timeout (5 s per sign-in).
//! 2. The runner waits like Playwright: a click returns once the navigation it started has
//!    committed, never for a navigation the page starts later, and `goto` / `reload` return at
//!    the load event. `use.settleMode: 'smart'` brings back the smart settle.
//! 3. The edges of that wait: no new document (a 204, a download), a fragment, a navigation
//!    that never commits (a timeout error), the actions that do not wait, a dialog, a reload
//!    against a slow server.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

const SIGN_IN_PAGE: &str = r#"<!doctype html><html><head><title>sign in</title></head><body>
<form id="f"><button type="submit">Sign in</button><button type="button" id="bad">Bad sign in</button></form>
<script>
document.getElementById('f').addEventListener('submit', async (e) => {
  e.preventDefault();
  const res = await fetch('/api/login', { method: 'POST', headers: { 'content-type': 'application/json' }, body: '{"u":"a"}' });
  if (res.ok) location.assign('/home');
});
document.getElementById('bad').addEventListener('click', async () => {
  await fetch('/api/refused', { method: 'POST', body: 'x' });
  location.assign('/home');
});
</script></body></html>"#;

const FETCH_THEN_NAV_PAGE: &str = r#"<!doctype html><html><head><title>later</title></head><body>
<button id="go">Save</button>
<script>
document.getElementById('go').addEventListener('click', async () => {
  await fetch('/api/slower');
  location.assign('/home');
});
</script></body></html>"#;

/// A single-page app: the click saves, then changes the URL with the History API, then the
/// fragment.
const SPA_PAGE: &str = r#"<!doctype html><html><head><title>spa</title></head><body>
<button id="save">Save draft</button><h2 id="state">editing</h2>
<script>
document.getElementById('save').addEventListener('click', async () => {
  await fetch('/api/slow');
  history.pushState({}, '', '/spa/42');
  document.getElementById('state').textContent = 'saved';
  setTimeout(() => { location.hash = 'done'; document.getElementById('state').textContent = 'done'; }, 50);
});
</script></body></html>"#;

const LINKS_PAGE: &str = r#"<!doctype html><html><head><title>links</title></head><body>
<a href="/home">Home link</a>
<a href="/slow-home">Slow link</a>
<form action="/slow-home" method="get"><button type="submit">Submit form</button></form>
<form action="/home" method="get"><input name="q" aria-label="Search"></form>
</body></html>"#;

/// The DOM never goes quiet, and a request started at load answers 600 ms later.
const TICKING_PAGE: &str = r#"<!doctype html><html><head><title>ticking</title></head><body>
<div id="t">0</div>
<script>
let n = 0;
setInterval(() => { document.getElementById('t').textContent = String(++n); }, 10);
window.addEventListener('load', () => {
  fetch('/api/slow').then((r) => r.text()).then(() => { document.body.dataset.fetched = '1'; });
});
</script></body></html>"#;

const HOME_PAGE: &str = r#"<!doctype html><html><head><title>home</title></head><body><h1>Home</h1></body></html>"#;

/// Links whose navigation ends without a new document, or takes long, or never commits.
const EDGES_PAGE: &str = r##"<!doctype html><html><head><title>edges</title></head><body>
<a href="/no-content">Empty link</a>
<a href="/download">Download link</a>
<a href="#section">Section link</a>
<a href="/very-slow-home">Very slow link</a>
<a href="/hang">Hanging link</a>
<form action="/very-slow-home" method="get"><input name="q" aria-label="Query"></form>
<button id="del" onclick="if (confirm('Sure?')) document.getElementById('r').textContent = 'deleted'">Delete</button>
<div id="r"></div>
<button id="load" onclick="fetch('/api/data').then((r) => r.json()).then((d) => { document.getElementById('data').textContent = d.v; })">Load data</button>
<div id="data"></div>
<h2 id="section">Section</h2>
</body></html>"##;

/// A spinner hides 50 ms after the script runs and moves the buttons up: a click computed just
/// before lands beside its button unless it is checked and tried again.
const SHIFT_PAGE: &str = r#"<!doctype html><html><head><title>shift</title></head>
<body style="margin:0;padding:24px;font-family:sans-serif;">
  <h1>Plans</h1>
  <div id="spinner">Loading...</div>
  <div class="plan-card">Basic <button type="button" class="choose">Choose</button></div>
  <div class="plan-card">Enterprise <button type="button" class="choose">Choose</button></div>
  <div id="chosen"></div>
  <script>
    setTimeout(() => { document.getElementById('spinner').style.display = 'none'; }, 50);
    document.querySelectorAll('.choose').forEach((b, i) => {
      b.addEventListener('click', () => { document.getElementById('chosen').innerText = 'plan-' + i; });
    });
  </script>
</body></html>"#;

/// The banner goes away on the pointer's first move into the page (as a hint closing on
/// activity), which moves Basic to where Enterprise was: a click on Enterprise computed before
/// lands on Basic unless it is checked and tried again.
const SHIFT_ONTO_PAGE: &str = r#"<!doctype html><html><head><title>shift onto</title>
<style>body{margin:0;padding:0;font-family:sans-serif} #banner,.plan{height:40px;margin:0;display:block;width:240px;box-sizing:border-box}</style></head>
<body>
  <div id="banner">Pick a plan</div>
  <button type="button" class="plan" id="enterprise">Enterprise</button>
  <button type="button" class="plan" id="basic">Basic</button>
  <div id="chosen">none</div>
  <div id="basic-clicks">0</div>
  <script>
    window.addEventListener('mousemove', (e) => {
      if (e.clientX < 5 && e.clientY < 5) return;
      document.getElementById('banner').style.display = 'none';
    }, { capture: true });
    document.getElementById('enterprise').addEventListener('click', () => { document.getElementById('chosen').textContent = 'enterprise'; });
    document.getElementById('basic').addEventListener('click', () => {
      const n = document.getElementById('basic-clicks');
      n.textContent = String(Number(n.textContent) + 1);
      document.getElementById('chosen').textContent = 'basic';
    });
  </script>
</body></html>"#;

/// Elements whose clicks an ancestor takes: a label over its hidden checkbox, a row under a
/// text that lets the pointer through.
const ANCESTOR_PAGE: &str = r#"<!doctype html><html><head><title>ancestor</title></head>
<body style="font-family:sans-serif">
  <label id="lbl" style="display:inline-block;position:relative;padding:10px;background:#eee">
    <input type="checkbox" id="custom" style="position:absolute;left:10px;top:10px;z-index:-1"> Accept the terms
  </label>
  <div id="row" style="padding:12px;margin-top:12px;background:#def;cursor:pointer"
       onclick="document.getElementById('opened').textContent = 'opened'">
    <span id="row-text" style="pointer-events:none">Open the row</span>
  </div>
  <div id="opened"></div>
</body></html>"#;

/// Answers 2.2 s late, past the 2 s Chromium's history waits used to give a new document.
const SLOW_RELOAD_PAGE: &str = r#"<!doctype html><html><head><title>slow reload</title></head><body><h1>Slow</h1></body></html>"#;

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
                let mut buf = [0u8; 8192];
                let n = socket.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req.split_whitespace().nth(1).unwrap_or("/").split('?').next().unwrap_or("/").to_string();
                let html = "text/html; charset=utf-8";
                match path.as_str() {
                    "/sign-in" => respond(&mut socket, "200 OK", html, SIGN_IN_PAGE),
                    "/home" => respond(&mut socket, "200 OK", html, HOME_PAGE),
                    "/later" => respond(&mut socket, "200 OK", html, FETCH_THEN_NAV_PAGE),
                    "/spa" => respond(&mut socket, "200 OK", html, SPA_PAGE),
                    "/links" => respond(&mut socket, "200 OK", html, LINKS_PAGE),
                    "/ticking" => respond(&mut socket, "200 OK", html, TICKING_PAGE),
                    "/slow-home" => {
                        std::thread::sleep(std::time::Duration::from_millis(300));
                        respond(&mut socket, "200 OK", html, HOME_PAGE)
                    }
                    "/very-slow-home" => {
                        std::thread::sleep(std::time::Duration::from_millis(1500));
                        respond(&mut socket, "200 OK", html, HOME_PAGE)
                    }
                    "/edges" => respond(&mut socket, "200 OK", html, EDGES_PAGE),
                    "/shift" => respond(&mut socket, "200 OK", html, SHIFT_PAGE),
                    "/shift-onto" => respond(&mut socket, "200 OK", html, SHIFT_ONTO_PAGE),
                    "/ancestor" => respond(&mut socket, "200 OK", html, ANCESTOR_PAGE),
                    "/no-content" => {
                        let _ = socket.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
                    }
                    "/download" => {
                        let body = "a,b\n1,2\n";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/csv\r\nContent-Disposition: attachment; filename=\"report.csv\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(resp.as_bytes());
                    }
                    "/hang" => {
                        std::thread::sleep(std::time::Duration::from_millis(4000));
                        respond(&mut socket, "200 OK", html, HOME_PAGE)
                    }
                    "/slow-reload" => {
                        std::thread::sleep(std::time::Duration::from_millis(2200));
                        respond(&mut socket, "200 OK", html, SLOW_RELOAD_PAGE)
                    }
                    "/api/slow" => {
                        std::thread::sleep(std::time::Duration::from_millis(600));
                        respond(&mut socket, "200 OK", "application/json", r#"{"ok":true}"#)
                    }
                    "/api/slower" => {
                        std::thread::sleep(std::time::Duration::from_millis(1500));
                        respond(&mut socket, "200 OK", "application/json", r#"{"ok":true}"#)
                    }
                    "/api/data" => respond(&mut socket, "200 OK", "application/json", r#"{"v":"server"}"#),
                    "/api/login" => respond(&mut socket, "200 OK", "application/json", r#"{"ok":true}"#),
                    "/api/refused" => respond(&mut socket, "400 Bad Request", "application/json", r#"{"error":"no"}"#),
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

fn engines() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        &["chromium", "webkit"]
    } else {
        &["chromium"]
    }
}

impl RunnerEnv {
    fn new(name: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("pr-v036p-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let runtime_dir = base.join("runtime");
        let project_dir = base.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        let env = Self { runtime_dir, project_dir };
        let projects: String = engines()
            .iter()
            .map(|e| format!("    {{ name: '{e}', use: {{ engine: '{e}' }} }},\n"))
            .collect();
        env.write(
            "playright.config.ts",
            &format!(
                "import {{ defineConfig }} from '@crewkit/playright';\n\
                 export default defineConfig({{\n  testDir: './tests',\n  projects: [\n{projects}  ],\n}});\n"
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
                "no JSON report for {args:?}:\n{}{}",
                stdout,
                String::from_utf8_lossy(&out.stderr)
            )
        });
        serde_json::from_str(&stdout[start..]).expect("bad JSON report")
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

fn assert_passed_everywhere(report: &Value, titles: &[&str]) {
    let tests = report["tests"].as_array().expect("tests array");
    let mut failures = Vec::new();
    for title in titles {
        for &engine in engines() {
            match tests.iter().find(|t| t["title"] == *title && t["engine"] == engine) {
                None => failures.push(format!("{title} on {engine}: no result")),
                Some(r) if r["status"] != "passed" => failures.push(format!(
                    "{title} on {engine}: {} ({})",
                    r["status"],
                    r["errorMessage"].as_str().unwrap_or("").lines().take(3).collect::<Vec<_>>().join(" | ")
                )),
                Some(_) => {}
            }
        }
    }
    assert!(failures.is_empty(), "FAILED:\n{}", failures.join("\n"));
}

const NAV_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';

test('a click that fetches then navigates away returns at once', async ({ page }) => {
  await page.goto(B + '/sign-in');
  const t0 = Date.now();
  await page.getByRole('button', { name: 'Sign in', exact: true }).click();
  const took = Date.now() - t0;
  await expect(page).toHaveURL(B + '/home');
  await expect(page.getByRole('heading', { name: 'Home' })).toBeVisible();
  expect(took).toBeLessThan(1500);
});

test('a refused request followed by a navigation does not hold the click either', async ({ page }) => {
  await page.goto(B + '/sign-in');
  const t0 = Date.now();
  await page.getByRole('button', { name: 'Bad sign in' }).click();
  const took = Date.now() - t0;
  await expect(page).toHaveURL(B + '/home');
  expect(took).toBeLessThan(1500);
});

// The smart settle waits for requests: it must forget those of a document that is gone.
test.describe('with settleMode smart', () => {
  test.use({ settleMode: 'smart' });

  test('the smart settle does not wait for the fetch of a page that navigated away', async ({ page }) => {
    await page.goto(B + '/sign-in');
    const t0 = Date.now();
    await page.getByRole('button', { name: 'Sign in', exact: true }).click();
    const took = Date.now() - t0;
    expect(page.url()).toBe(B + '/home');
    expect(took).toBeLessThan(1500);
  });
});
"#;

#[test]
fn test_v036_click_that_navigates_after_a_fetch() {
    let base = start_server();
    let env = RunnerEnv::new("nav");
    env.write("tests/nav.spec.ts", &NAV_SPEC.replace("__BASE__", &base));
    let report = env.test_json(&["tests/nav.spec.ts"]);
    assert_passed_everywhere(
        &report,
        &[
            "a click that fetches then navigates away returns at once",
            "a refused request followed by a navigation does not hold the click either",
            "the smart settle does not wait for the fetch of a page that navigated away",
        ],
    );
}

const LATER_NAV_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';

// The fetch answers 1.5 s later.
test('a click does not wait for a navigation the page starts after a fetch', async ({ page }) => {
  await page.goto(B + '/later');
  const t0 = Date.now();
  await page.getByRole('button', { name: 'Save' }).click();
  const took = Date.now() - t0;
  await expect(page).toHaveURL(B + '/home');
  expect(page.url()).toBe(B + '/home');
  expect(took).toBeLessThan(1000);
});

test.describe('with settleMode smart', () => {
  test.use({ settleMode: 'smart' });

  test('a click waits for the page to settle, its later navigation included', async ({ page }) => {
    await page.goto(B + '/later');
    const t0 = Date.now();
    await page.getByRole('button', { name: 'Save' }).click();
    const took = Date.now() - t0;
    expect(page.url()).toBe(B + '/home');
    expect(took).toBeGreaterThan(1000);
  });
});

test('page.url() follows a later navigation once a locator assertion saw the new page', async ({ page }) => {
  await page.goto(B + '/later');
  await page.getByRole('button', { name: 'Save' }).click();
  await expect(page.getByRole('heading', { name: 'Home' })).toBeVisible();
  expect(page.url()).toBe(B + '/home');
});

test('expect.poll on page.url() sees a later navigation', async ({ page }) => {
  await page.goto(B + '/later');
  await page.getByRole('button', { name: 'Save' }).click();
  await expect.poll(() => page.url()).toBe(B + '/home');
});

test('page.url() follows History API and fragment changes the page makes later', async ({ page }) => {
  await page.goto(B + '/spa');
  await page.getByRole('button', { name: 'Save draft' }).click();
  await expect(page.locator('#state')).toHaveText('saved');
  expect(page.url()).toBe(B + '/spa/42');
  await expect(page.locator('#state')).toHaveText('done');
  expect(page.url()).toBe(B + '/spa/42#done');
});
"#;

#[test]
fn test_v036_click_does_not_wait_for_a_later_navigation() {
    let base = start_server();
    let env = RunnerEnv::new("later");
    env.write("tests/later.spec.ts", &LATER_NAV_SPEC.replace("__BASE__", &base));
    let report = env.test_json(&["tests/later.spec.ts"]);
    assert_passed_everywhere(
        &report,
        &[
            "a click does not wait for a navigation the page starts after a fetch",
            "a click waits for the page to settle, its later navigation included",
            "page.url() follows a later navigation once a locator assertion saw the new page",
            "expect.poll on page.url() sees a later navigation",
            "page.url() follows History API and fragment changes the page makes later",
        ],
    );
}

const CLICK_NAV_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';

test('a click on a link returns once the new page committed', async ({ page }) => {
  await page.goto(B + '/links');
  const t0 = Date.now();
  await page.getByRole('link', { name: 'Home link' }).click();
  const took = Date.now() - t0;
  expect(page.url()).toBe(B + '/home');
  expect(took).toBeLessThan(1000);
});

test('a click on a link to a slow page waits for its commit', async ({ page }) => {
  await page.goto(B + '/links');
  await page.getByRole('link', { name: 'Slow link' }).click();
  expect(page.url()).toBe(B + '/slow-home');
});

test('a click that submits a form waits for the commit', async ({ page }) => {
  await page.goto(B + '/links');
  await page.getByRole('button', { name: 'Submit form' }).click();
  expect(page.url()).toBe(B + '/slow-home?');
});

test('pressing Enter in a form field waits for the commit', async ({ page }) => {
  await page.goto(B + '/links');
  await page.getByRole('textbox', { name: 'Search' }).fill('x');
  await page.getByRole('textbox', { name: 'Search' }).press('Enter');
  expect(page.url()).toBe(B + '/home?q=x');
});
"#;

#[test]
fn test_v036_click_waits_for_the_navigation_it_started() {
    let base = start_server();
    let env = RunnerEnv::new("clicknav");
    env.write("tests/clicknav.spec.ts", &CLICK_NAV_SPEC.replace("__BASE__", &base));
    let report = env.test_json(&["tests/clicknav.spec.ts"]);
    assert_passed_everywhere(
        &report,
        &[
            "a click on a link returns once the new page committed",
            "a click on a link to a slow page waits for its commit",
            "a click that submits a form waits for the commit",
            "pressing Enter in a form field waits for the commit",
        ],
    );
}

/// `fetched` is set 600 ms after the load event; the DOM never goes quiet.
const LOAD_WAIT_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';
const fetched = (page) => page.evaluate(() => document.body.dataset.fetched ?? null);

test('goto returns at the load event', async ({ page }) => {
  await page.goto(B + '/ticking');
  expect(await fetched(page)).toBeNull();
});

test('reload returns at the load event', async ({ page }) => {
  await page.goto(B + '/ticking');
  await page.reload();
  expect(await fetched(page)).toBeNull();
});

test.describe('with settleMode smart', () => {
  test.use({ settleMode: 'smart' });

  test('goto waits for the page to settle', async ({ page }) => {
    await page.goto(B + '/ticking');
    expect(await fetched(page)).toBe('1');
  });

  test('reload waits for the page to settle', async ({ page }) => {
    await page.goto(B + '/ticking', { waitUntil: 'load' });
    await page.reload();
    expect(await fetched(page)).toBe('1');
  });
});
"#;

#[test]
fn test_v036_goto_and_reload_wait_for_the_load_event() {
    let base = start_server();
    let env = RunnerEnv::new("load");
    env.write("tests/load.spec.ts", &LOAD_WAIT_SPEC.replace("__BASE__", &base));
    let report = env.test_json(&["tests/load.spec.ts"]);
    assert_passed_everywhere(
        &report,
        &[
            "goto returns at the load event",
            "reload returns at the load event",
            "goto waits for the page to settle",
            "reload waits for the page to settle",
        ],
    );
}

const EDGES_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';

test('a click on a link answered with a 204 returns and stays on the page', async ({ page }) => {
  await page.goto(B + '/edges');
  const t0 = Date.now();
  await page.getByRole('link', { name: 'Empty link' }).click();
  expect(Date.now() - t0).toBeLessThan(2000);
  expect(page.url()).toBe(B + '/edges');
});

test('page.url() still follows the History API after a link answered with a 204', async ({ page }) => {
  await page.goto(B + '/edges');
  await page.getByRole('link', { name: 'Empty link' }).click();
  await page.evaluate(() => history.pushState({}, '', '/edges/after'));
  await expect.poll(() => page.url()).toBe(B + '/edges/after');
});

test('a click on a download link returns and stays on the page', async ({ page }) => {
  await page.goto(B + '/edges');
  const t0 = Date.now();
  await page.getByRole('link', { name: 'Download link' }).click();
  expect(Date.now() - t0).toBeLessThan(2000);
  expect(page.url()).toBe(B + '/edges');
});

test('a click on a fragment link returns with the fragment in page.url()', async ({ page }) => {
  await page.goto(B + '/edges');
  await page.getByRole('link', { name: 'Section link' }).click();
  expect(page.url()).toBe(B + '/edges#section');
});

test('a click whose navigation never commits fails once the action timeout is spent', async ({ page }) => {
  await page.goto(B + '/edges');
  const t0 = Date.now();
  let message = '';
  try {
    await page.getByRole('link', { name: 'Hanging link' }).click({ timeout: 1000 });
  } catch (err) {
    message = String(err);
  }
  expect(message).toContain('Timeout 1000ms exceeded');
  expect(Date.now() - t0).toBeLessThan(2500);
});

// The page answers 1.5 s later: an action that waited would take that long.
test('dblclick does not wait for the navigation it starts', async ({ page }) => {
  await page.goto(B + '/edges');
  const t0 = Date.now();
  await page.getByRole('link', { name: 'Very slow link' }).dblclick();
  expect(Date.now() - t0).toBeLessThan(1000);
  await expect(page).toHaveURL(B + '/very-slow-home');
});

test('page.keyboard.press does not wait for the navigation it starts', async ({ page }) => {
  await page.goto(B + '/edges');
  await page.getByRole('textbox', { name: 'Query' }).fill('x');
  const t0 = Date.now();
  await page.keyboard.press('Enter');
  expect(Date.now() - t0).toBeLessThan(1000);
  await expect(page).toHaveURL(B + '/very-slow-home?q=x');
});

test('noWaitAfter returns right after the click', async ({ page }) => {
  await page.goto(B + '/edges');
  const t0 = Date.now();
  await page.getByRole('link', { name: 'Very slow link' }).click({ noWaitAfter: true });
  expect(Date.now() - t0).toBeLessThan(1000);
  await expect(page).toHaveURL(B + '/very-slow-home');
});

test('a click that opens a confirm dialog returns, and the dialog is answered', async ({ page }) => {
  await page.goto(B + '/edges');
  page.on('dialog', (dialog) => dialog.accept());
  const t0 = Date.now();
  await page.getByRole('button', { name: 'Delete' }).click();
  expect(Date.now() - t0).toBeLessThan(2000);
  await expect(page.locator('#r')).toHaveText('deleted');
});

test('a click right after goto lands on its element while the page moves it', async ({ page }) => {
  for (let i = 0; i < 5; i++) {
    await page.goto(B + '/shift');
    await page.locator('.plan-card').filter({ hasText: 'Enterprise' }).locator('button').click();
    await expect(page.locator('#chosen')).toHaveText('plan-1', { timeout: 1000 });
  }
});

test('a click the page moves onto another button is not delivered to it', async ({ page }) => {
  await page.goto(B + '/shift-onto');
  await page.mouse.move(1, 1);
  await page.locator('#enterprise').click({ timeout: 5000 });
  await expect(page.locator('#chosen')).toHaveText('enterprise', { timeout: 1000 });
  await expect(page.locator('#basic-clicks')).toHaveText('0');
});

test('an ancestor that takes the click for its element still gets it', async ({ page }) => {
  await page.goto(B + '/ancestor');
  await page.locator('#custom').check({ timeout: 3000 });
  await expect(page.locator('#custom')).toBeChecked();
  await page.locator('#custom').uncheck({ timeout: 3000 });
  await expect(page.locator('#custom')).not.toBeChecked();
  await page.locator('#row-text').click({ timeout: 3000 });
  await expect(page.locator('#opened')).toHaveText('opened');
});

// The smart settle holds the click until the fetch ends, and the fetch waits for its route
// handler, which changes the routes: those must not queue behind the click.
test.describe('with settleMode smart', () => {
  test.use({ settleMode: 'smart' });

  test('a route handler can change routes while the click waits for its request', async ({ page }) => {
    await page.goto(B + '/edges');
    await page.route('**/api/data', async (route) => {
      await page.route('**/api/other', (r) => r.abort());
      await route.fulfill({ status: 200, contentType: 'application/json', body: '{"v":"routed"}' });
    });
    const t0 = Date.now();
    await page.getByRole('button', { name: 'Load data' }).click({ timeout: 5000 });
    expect(Date.now() - t0).toBeLessThan(3000);
    await expect(page.locator('#data')).toHaveText('routed');
  });
});

test('reload against a slow server returns on the new document', async ({ page }) => {
  await page.goto(B + '/slow-reload', { timeout: 15000 });
  await page.evaluate(() => { (window as any).__old = true; });
  await page.reload({ timeout: 15000 });
  expect(await page.evaluate(() => (window as any).__old ?? null)).toBeNull();
});
"#;

#[test]
fn test_v036_navigation_wait_edges() {
    let base = start_server();
    let env = RunnerEnv::new("edges");
    env.write("tests/edges.spec.ts", &EDGES_SPEC.replace("__BASE__", &base));
    let report = env.test_json(&["tests/edges.spec.ts"]);
    assert_passed_everywhere(
        &report,
        &[
            "a click on a link answered with a 204 returns and stays on the page",
            "page.url() still follows the History API after a link answered with a 204",
            "a click on a download link returns and stays on the page",
            "a click on a fragment link returns with the fragment in page.url()",
            "a click whose navigation never commits fails once the action timeout is spent",
            "dblclick does not wait for the navigation it starts",
            "page.keyboard.press does not wait for the navigation it starts",
            "noWaitAfter returns right after the click",
            "a click that opens a confirm dialog returns, and the dialog is answered",
            "reload against a slow server returns on the new document",
            "a click right after goto lands on its element while the page moves it",
            "a click the page moves onto another button is not delivered to it",
            "an ancestor that takes the click for its element still gets it",
            "a route handler can change routes while the click waits for its request",
        ],
    );
}
