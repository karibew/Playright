//! Playwright's `:visible` pseudo-class in CSS locators (issue #10): `locator('a:visible')`
//! matches only the visible elements, as Playwright's CSS engine does. Native
//! `querySelectorAll` rejects `:visible`, so before the fix such a locator matched nothing.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

const VISIBLE_PAGE: &str = r##"<!doctype html><html><head><title>visible</title></head><body>
<nav aria-label="Crumbs">
  <a href="#a" style="display:none" aria-current="page">Hidden</a>
  <a href="#b" aria-current="page">Shown</a>
</nav>
<section style="display:none"><p class="x">In hidden</p></section>
<section><p class="x">In shown</p></section>
<span title="a:visible">Literal</span>
<ul><li class="i" style="display:none">h</li><li class="i">s1</li><li class="i">s2</li></ul>
</body></html>"##;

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
                    "/visible" => respond(&mut socket, "200 OK", html, VISIBLE_PAGE),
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
        let base = std::env::temp_dir().join(format!("pr-cssvis-{name}-{}-{id}", std::process::id()));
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
        // `PLAYRIGHT_TEST_JS_RUNTIME=node cargo test …` replays this file on Node (the built
        // `dist/`), the runtime npm users get, instead of Bun.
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
    assert_eq!(tests.len(), titles.len() * engines().len(), "unexpected test count in {report:#}");
}

const VISIBLE_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';

test('v1 :visible in a CSS locator picks the visible match', async ({ page }) => {
  await page.goto(B + '/visible');
  await expect(page.locator('[aria-current="page"]:visible')).toHaveText('Shown');
  await expect(page.locator('[aria-current="page"]:visible')).toHaveCount(1);
  await expect(page.locator('[aria-current="page"]')).toHaveCount(2);
});

test('v2 :visible in any compound, with every combinator, a list and chaining', async ({ page }) => {
  await page.goto(B + '/visible');
  await expect(page.locator('section:visible > p.x')).toHaveText('In shown');
  await expect(page.locator('section:visible p')).toHaveText('In shown');
  await expect(page.locator('p.x:visible')).toHaveText('In shown');
  await expect(page.locator('p:visible.x')).toHaveText('In shown');
  await expect(page.locator('li.i:visible + li')).toHaveText('s2');
  await expect(page.locator('li.i:visible ~ li.i')).toHaveText('s2');
  await expect(page.locator('li.i ~ li.i:visible')).toHaveText(['s1', 's2']);
  await expect(page.locator('li.i:visible, [aria-current="page"]:visible')).toHaveText(['Shown', 's1', 's2']);
  await expect(page.locator('nav').locator('a:visible')).toHaveText('Shown');
  await expect(page.locator('nav :visible')).toHaveText('Shown');
  // `:visible` inside a quoted attribute value is text, not the pseudo-class.
  await expect(page.locator('[title="a:visible"]')).toHaveText('Literal');
  await expect(page.locator('[title="a:visible"]:visible')).toHaveText('Literal');
  // Malformed selectors stay errors (no match) instead of turning into looser ones; an escape
  // after `:visible` continues the identifier, so `:visible\31` is an unknown pseudo-class.
  await expect(page.locator('> a:visible')).toHaveCount(0);
  await expect(page.locator('a:visible >')).toHaveCount(0);
  await expect(page.locator('a:visible,')).toHaveCount(0);
  await expect(page.locator('a:visible\\31')).toHaveCount(0);
  // It follows visibility changes, as every locator re-resolves.
  await page.evaluate(() => { (document.querySelector('section') as HTMLElement).style.display = 'block'; });
  await expect(page.locator('section:visible > p.x')).toHaveText(['In hidden', 'In shown']);
});
"#;

#[test]
fn test_css_visible_pseudo_class_matches_playwright() {
    let base = start_server();
    let env = RunnerEnv::new("visible");
    env.write("tests/visible.spec.ts", &VISIBLE_SPEC.replace("__BASE__", &base));
    let report = env.test_json(&["tests/visible.spec.ts"]);
    assert_passed_on_all_engines(
        &report,
        &[
            "v1 :visible in a CSS locator picks the visible match",
            "v2 :visible in any compound, with every combinator, a list and chaining",
        ],
    );
}
