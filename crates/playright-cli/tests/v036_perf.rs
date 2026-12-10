//! v0.3.6 performance regressions, on every engine of the host.
//!
//! 1. A click whose page sends a `fetch` and then navigates away without reading the response
//!    (a sign-in form) returns as soon as the new page settled. Chromium never reports the end
//!    of such a request, and 0.3.5 waited for it until the action timeout (5 s per sign-in).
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

const HOME_PAGE: &str = r#"<!doctype html><html><head><title>home</title></head><body><h1>Home</h1></body></html>"#;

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
        ],
    );
}
