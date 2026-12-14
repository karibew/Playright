//! Issue #57: `expect(locator).toHaveJSProperty`, `toHaveRole`, and `toHaveAccessibleErrorMessage`.
//!
//! Runs on both Chromium and WebKit (macOS) to verify dual-engine parity, auto-retrying, `.not`,
//! `.soft`, `timeout`, strict mode, missing element handling, and WAI-ARIA 1.2 compliance.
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
<html lang="en">
<head><meta charset="utf-8"><title>expect #57</title></head>
<body>
  <!-- toHaveJSProperty targets -->
  <div id="js-target" class="dup">target</div>
  <div id="js-target-2" class="dup">target2</div>
  <input id="js-check" type="checkbox" checked />
  <input id="js-input" type="text" value="hello" />

  <!-- toHaveRole targets -->
  <button id="r-btn">Click</button>
  <a id="r-link" href="#top">Go</a>
  <a id="r-nolink">No href</a>
  <h2 id="r-heading">Heading</h2>
  <input id="r-checkbox" type="checkbox" />
  <input id="r-text" type="text" />
  <select id="r-combo"><option>A</option></select>
  <select id="r-listbox" multiple><option>A</option></select>
  <img id="r-img" alt="photo" src="data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7" />
  <img id="r-img-pres" alt="" src="data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7" />
  <nav id="r-nav">Nav</nav>
  <section id="r-region" aria-label="Details">Details</section>
  <section id="r-section-unnamed">Unnamed</section>
  <table id="r-table"><tr><td>Cell</td></tr></table>
  <div id="r-div">Plain</div>
  <div id="r-alert" role="alert">Alert!</div>
  <a id="r-override" href="#x" role="button">Override</a>
  <button id="r-pres-conflict" role="presentation">Focusable button</button>
  <div id="r-dynamic">Will become dialog</div>

  <!-- toHaveAccessibleErrorMessage targets -->
  <input id="e-valid-err" type="text" aria-invalid="true" aria-errormessage="msg-required" />
  <span id="msg-required">  Email   is required.  </span>

  <input id="e-grammar" type="text" aria-invalid="grammar" aria-errormessage="msg-grammar" />
  <div id="msg-grammar">Grammar issue</div>

  <input id="e-spelling" type="text" aria-invalid="spelling" aria-errormessage="msg-spelling" />
  <div id="msg-spelling">Spelling mistake</div>

  <input id="e-not-invalid" type="text" aria-errormessage="msg-required" />
  <input id="e-invalid-false" type="text" aria-invalid="false" aria-errormessage="msg-required" />

  <input id="e-multi" type="text" aria-invalid="true" aria-errormessage="msg-1 msg-2" />
  <span id="msg-1">Too short</span>
  <span id="msg-2">Must contain a digit</span>

  <input id="e-hidden-ref" type="text" aria-invalid="true" aria-errormessage="msg-hidden-display msg-hidden-aria msg-visible-ok" />
  <span id="msg-hidden-display" style="display: none">Hidden display</span>
  <span id="msg-hidden-aria" aria-hidden="true">Hidden aria</span>
  <span id="msg-visible-ok">Visible error</span>

  <input id="e-hidden-only" type="text" aria-invalid="true" aria-errormessage="msg-hidden-vis" />
  <span id="msg-hidden-vis" style="visibility: hidden">Invisible error</span>

  <input id="e-hidden-child" type="text" aria-invalid="true" aria-errormessage="msg-with-hidden-child" />
  <div id="msg-with-hidden-child">Shown part <span style="display: none">Secret part</span></div>

  <input id="e-dangling" type="text" aria-invalid="true" aria-errormessage="does-not-exist" />

  <input id="e-dynamic" type="text" aria-invalid="false" aria-errormessage="msg-dynamic" />
  <span id="msg-dynamic" style="display: none">Initial error</span>

  <script>
    const el = document.getElementById('js-target');
    el.loaded = true;
    el.count = 42;
    el.label = 'alpha';
    el.empty = null;
    el.nanVal = NaN;
    el.infVal = Infinity;
    el.negZero = -0;
    el.meta = { nested: { ok: true }, items: [1, 'two', 3] };
  </script>
</body>
</html>
"##;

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
                let raw_path = req.split_whitespace().nth(1).unwrap_or("/");
                let path = raw_path.split('?').next().unwrap_or("/");
                let html = "text/html; charset=utf-8";
                match path {
                    "/page" => respond(&mut socket, "200 OK", html, PAGE),
                    "/favicon.ico" => respond(&mut socket, "204 No Content", "image/x-icon", ""),
                    _ => respond(&mut socket, "404 Not Found", html, "<!doctype html><title>404</title>"),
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
    fn new(name: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("pr-57-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let runtime_dir = base.join("runtime");
        let project_dir = base.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        let env = Self { runtime_dir, project_dir };
        let projects: String = PROJECTS
            .iter()
            .map(|p| format!("    {{ name: '{p}', use: {{ engine: '{p}' }} }},\n"))
            .collect();
        env.write(
            "playright.config.ts",
            &format!(
                "import {{ defineConfig }} from '@crewkit/playright';\n\
                 export default defineConfig({{\n  testDir: './tests',\n  workers: 1,\n  \
                 projects: [\n{projects}  ],\n}});\n"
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

fn assert_all_passed(report: &Value, titles: &[&str]) {
    let tests = report["tests"].as_array().expect("tests array");
    for title in titles {
        for project in PROJECTS {
            let r = tests
                .iter()
                .find(|t| t["title"] == *title && t["projectName"] == *project)
                .unwrap_or_else(|| panic!("no result titled {title:?} on {project} in {report:#}"));
            assert_eq!(r["status"], "passed", "{title} on {project}: {r:#}");
        }
    }
    assert_eq!(tests.len(), PROJECTS.len() * titles.len(), "unexpected test count in {report:#}");
}

const PRELUDE: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';
async function fails(p: Promise<unknown> | (() => unknown)): Promise<string> {
  try {
    if (typeof p === 'function') await p(); else await p;
  } catch (e) {
    return String((e as Error).message);
  }
  throw new Error('expected the assertion to fail, it passed');
}
"#;

const SPEC: &str = r#"
test('toHaveJSProperty', async ({ page }) => {
  await page.goto(B + '/page');
  const el = page.locator('#js-target');

  // Primitives, special numbers, null, undefined
  await expect(el).toHaveJSProperty('loaded', true);
  await expect(el).toHaveJSProperty('count', 42);
  await expect(el).toHaveJSProperty('label', 'alpha');
  await expect(el).toHaveJSProperty('empty', null);
  await expect(el).toHaveJSProperty('missingProp', undefined);
  await expect(el).toHaveJSProperty('nanVal', NaN);
  await expect(el).toHaveJSProperty('infVal', Infinity);
  await expect(el).toHaveJSProperty('negZero', -0);
  await expect(el).not.toHaveJSProperty('negZero', 0);
  await expect(el).not.toHaveJSProperty('empty', undefined);
  await expect(el).not.toHaveJSProperty('missingProp', null);

  // Deep equality on plain objects & arrays + asymmetric matchers
  await expect(el).toHaveJSProperty('meta', { nested: { ok: true }, items: [1, 'two', 3] });
  await expect(el).toHaveJSProperty('meta', expect.objectContaining({
    items: expect.arrayContaining(['two']),
  }));
  await expect(el).toHaveJSProperty('count', expect.any(Number));

  // Built-in DOM properties
  await expect(page.locator('#js-check')).toHaveJSProperty('checked', true);
  await expect(page.locator('#js-input')).toHaveJSProperty('value', 'hello');
  await expect(page.locator('#js-input')).toHaveJSProperty('tagName', 'INPUT');

  // Auto-retrying when property mutates asynchronously
  await page.evaluate(() => setTimeout(() => { (document.getElementById('js-target') as any).count = 99; }, 150));
  await expect(el).toHaveJSProperty('count', 99);

  // Negation & failure messages
  await expect(el).not.toHaveJSProperty('count', 42);
  const bad = await fails(expect(el).toHaveJSProperty('count', 123, { timeout: 200 }));
  expect(bad).toContain('toHaveJSProperty("count")');
  expect(bad).toContain('Expected: 123');
  expect(bad).toContain('Received: 99');

  const neg = await fails(expect(el).not.toHaveJSProperty('count', 99, { timeout: 200 }));
  expect(neg).toContain('not.toHaveJSProperty("count")');

  // Missing element fails in both directions
  const missPos = await fails(expect(page.locator('#nope')).toHaveJSProperty('loaded', true, { timeout: 200 }));
  expect(missPos).toContain('element not found');
  const missNeg = await fails(expect(page.locator('#nope')).not.toHaveJSProperty('loaded', true, { timeout: 200 }));
  expect(missNeg).toContain('element not found');

  // Strict mode violation (>1 match)
  const strict = await fails(expect(page.locator('.dup')).toHaveJSProperty('tagName', 'DIV', { timeout: 200 }));
  expect(strict.toLowerCase()).toContain('strict');
});

test('toHaveRole', async ({ page }) => {
  await page.goto(B + '/page');

  // Implicit HTML roles
  await expect(page.locator('#r-btn')).toHaveRole('button');
  await expect(page.locator('#r-link')).toHaveRole('link');
  await expect(page.locator('#r-heading')).toHaveRole('heading');
  await expect(page.locator('#r-checkbox')).toHaveRole('checkbox');
  await expect(page.locator('#r-text')).toHaveRole('textbox');
  await expect(page.locator('#r-combo')).toHaveRole('combobox');
  await expect(page.locator('#r-listbox')).toHaveRole('listbox');
  await expect(page.locator('#r-img')).toHaveRole('img');
  await expect(page.locator('#r-img-pres')).toHaveRole('presentation');
  await expect(page.locator('#r-nav')).toHaveRole('navigation');
  await expect(page.locator('#r-region')).toHaveRole('region');
  await expect(page.locator('#r-table')).toHaveRole('table');

  // Elements without an implicit role
  await expect(page.locator('#r-nolink')).not.toHaveRole('link');
  await expect(page.locator('#r-section-unnamed')).not.toHaveRole('region');
  await expect(page.locator('#r-div')).not.toHaveRole('button');

  // Explicit roles & overrides & presentation conflict
  await expect(page.locator('#r-alert')).toHaveRole('alert');
  await expect(page.locator('#r-override')).toHaveRole('button');
  await expect(page.locator('#r-override')).not.toHaveRole('link');
  await expect(page.locator('#r-pres-conflict')).toHaveRole('button');

  // Auto-retrying when role changes asynchronously
  await page.evaluate(() => setTimeout(() => {
    document.getElementById('r-dynamic')!.setAttribute('role', 'dialog');
  }, 150));
  await expect(page.locator('#r-dynamic')).toHaveRole('dialog');

  // Failure messages
  const bad = await fails(expect(page.locator('#r-btn')).toHaveRole('link', { timeout: 200 }));
  expect(bad).toContain('toHaveRole(expected)');
  expect(bad).toContain('"link"');
  expect(bad).toContain('"button"');

  const neg = await fails(expect(page.locator('#r-btn')).not.toHaveRole('button', { timeout: 200 }));
  expect(neg).toContain('not.toHaveRole(expected)');

  // Missing element fails in both directions
  await fails(expect(page.locator('#nope')).toHaveRole('button', { timeout: 200 }));
  await fails(expect(page.locator('#nope')).not.toHaveRole('button', { timeout: 200 }));

  // Strict mode violation
  const strict = await fails(expect(page.locator('.dup')).toHaveRole('button', { timeout: 200 }));
  expect(strict.toLowerCase()).toContain('strict');
});

test('toHaveAccessibleErrorMessage', async ({ page }) => {
  await page.goto(B + '/page');

  // Basic aria-invalid="true" + aria-errormessage (whitespace normalized)
  await expect(page.locator('#e-valid-err')).toHaveAccessibleErrorMessage('Email is required.');
  await expect(page.locator('#e-valid-err')).toHaveAccessibleErrorMessage(/email is required/i);
  await expect(page.locator('#e-valid-err')).toHaveAccessibleErrorMessage('email is required.', { ignoreCase: true });
  await expect(page.locator('#e-valid-err')).toHaveAccessibleErrorMessage(/EMAIL/, { ignoreCase: true });

  // aria-invalid="grammar" and "spelling"
  await expect(page.locator('#e-grammar')).toHaveAccessibleErrorMessage('Grammar issue');
  await expect(page.locator('#e-spelling')).toHaveAccessibleErrorMessage('Spelling mistake');

  // Per ARIA 1.2 spec: missing aria-invalid or aria-invalid="false" exposes NO error message
  await expect(page.locator('#e-not-invalid')).toHaveAccessibleErrorMessage('');
  await expect(page.locator('#e-not-invalid')).not.toHaveAccessibleErrorMessage('Email is required.');
  await expect(page.locator('#e-invalid-false')).toHaveAccessibleErrorMessage('');
  await expect(page.locator('#e-invalid-false')).not.toHaveAccessibleErrorMessage('Email is required.');

  // Multiple space-separated IDs
  await expect(page.locator('#e-multi')).toHaveAccessibleErrorMessage('Too short Must contain a digit');

  // Hidden referenced elements are excluded per ARIA 1.2 spec
  await expect(page.locator('#e-hidden-ref')).toHaveAccessibleErrorMessage('Visible error');
  await expect(page.locator('#e-hidden-only')).toHaveAccessibleErrorMessage('');
  await expect(page.locator('#e-hidden-child')).toHaveAccessibleErrorMessage('Shown part');

  // Dangling ID reference -> empty
  await expect(page.locator('#e-dangling')).toHaveAccessibleErrorMessage('');

  // Auto-retrying when aria-invalid and error visibility change asynchronously
  await page.evaluate(() => setTimeout(() => {
    document.getElementById('e-dynamic')!.setAttribute('aria-invalid', 'true');
    const msg = document.getElementById('msg-dynamic')!;
    msg.style.display = 'inline';
    msg.textContent = 'Now invalid';
  }, 150));
  await expect(page.locator('#e-dynamic')).toHaveAccessibleErrorMessage('Now invalid');

  // Failure messages
  const bad = await fails(expect(page.locator('#e-valid-err')).toHaveAccessibleErrorMessage('Wrong', { timeout: 200 }));
  expect(bad).toContain('toHaveAccessibleErrorMessage(expected)');
  expect(bad).toContain('Email is required.');

  const neg = await fails(expect(page.locator('#e-valid-err')).not.toHaveAccessibleErrorMessage('Email is required.', { timeout: 200 }));
  expect(neg).toContain('not.toHaveAccessibleErrorMessage(expected)');

  // Missing element fails in both directions
  await fails(expect(page.locator('#nope')).toHaveAccessibleErrorMessage('', { timeout: 200 }));
  await fails(expect(page.locator('#nope')).not.toHaveAccessibleErrorMessage('x', { timeout: 200 }));

  // Strict mode violation
  const strict = await fails(expect(page.locator('.dup')).toHaveAccessibleErrorMessage('', { timeout: 200 }));
  expect(strict.toLowerCase()).toContain('strict');
});

test('soft assertions for #57 matchers', async ({ page }) => {
  await page.goto(B + '/page');
  // Passing soft assertions succeed cleanly
  await expect.soft(page.locator('#js-target')).toHaveJSProperty('loaded', true);
  await expect.soft(page.locator('#r-btn')).toHaveRole('button');
  await expect.soft(page.locator('#e-valid-err')).toHaveAccessibleErrorMessage('Email is required.');
});
"#;

const SOFT_FAIL_SPEC: &str = r#"
test('soft assertion failures continue test and report errors', async ({ page }) => {
  await page.goto(B + '/page');
  await expect.soft(page.locator('#js-target')).toHaveJSProperty('count', 999, { timeout: 150 });
  await expect.soft(page.locator('#r-btn')).toHaveRole('link', { timeout: 150 });
  await expect.soft(page.locator('#e-valid-err')).toHaveAccessibleErrorMessage('Nope', { timeout: 150 });
  // Execution reached here despite 3 soft failures above:
  await expect(page.locator('#r-btn')).toHaveRole('button');
});
"#;

fn spec(body: &str, base: &str) -> String {
    format!("{PRELUDE}{body}").replace("__BASE__", base)
}

#[test]
fn test_expect_js_prop_role_error_message() {
    let base = start_server();
    let env = RunnerEnv::new("matchers");
    env.write("tests/matchers.spec.ts", &spec(SPEC, &base));
    let report = env.test_json(&["tests/matchers.spec.ts"]);
    assert_all_passed(
        &report,
        &[
            "toHaveJSProperty",
            "toHaveRole",
            "toHaveAccessibleErrorMessage",
            "soft assertions for #57 matchers",
        ],
    );
}

#[test]
fn test_expect_js_prop_role_error_message_soft_failures() {
    let base = start_server();
    let env = RunnerEnv::new("soft-fail");
    env.write("tests/soft.spec.ts", &spec(SOFT_FAIL_SPEC, &base));
    let report = env.test_json(&["tests/soft.spec.ts"]);
    let tests = report["tests"].as_array().expect("tests array");
    assert_eq!(tests.len(), PROJECTS.len());
    for project in PROJECTS {
        let r = tests
            .iter()
            .find(|t| t["projectName"] == *project)
            .unwrap_or_else(|| panic!("no result on {project}"));
        assert_eq!(r["status"], "failed", "expected soft failure on {project}: {r:#}");
        let err_str = r.to_string();
        assert!(err_str.contains("toHaveJSProperty"), "missing toHaveJSProperty on {project}: {err_str}");
        assert!(err_str.contains("toHaveRole"), "missing toHaveRole on {project}: {err_str}");
        assert!(err_str.contains("toHaveAccessibleErrorMessage"), "missing toHaveAccessibleErrorMessage on {project}: {err_str}");
    }
}
