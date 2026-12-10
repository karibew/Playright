//! A navigation the page starts itself (issue #4): `location.replace` / `location.assign` once a
//! fetch resolves, during `page.goto` or after a `click`. The action must return once the new
//! page is ready, not when its timeout (15 s navigation, 5 s action) runs out, whatever the
//! `settleMode`.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

const PLAIN_PAGE: &str = "<!doctype html><title>plain</title><h1>Plain</h1>";
const JS_REDIRECT_PAGE: &str = r#"<!doctype html><title>redirecting</title><h1>Redirecting</h1>
<script>fetch("/api").then(() => location.replace("/plain"))</script>"#;
const CLICK_REDIRECT_PAGE: &str = r#"<!doctype html><title>click</title><button id="go">Go</button>
<script>go.onclick = () => fetch("/api").then(() => location.assign("/plain"))</script>"#;
const CLICK_RELOAD_PAGE: &str = r#"<!doctype html><title>reload</title><button id="out">Sign out</button>
<script>out.onclick = () => fetch("/api", { method: "POST" }).then(() => location.reload())</script>"#;

fn respond(socket: &mut std::net::TcpStream, content_type: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
                    "/api" => respond(&mut socket, "application/json", "{}"),
                    "/plain" => respond(&mut socket, html, PLAIN_PAGE),
                    "/js-redirect" => respond(&mut socket, html, JS_REDIRECT_PAGE),
                    "/click-redirect" => respond(&mut socket, html, CLICK_REDIRECT_PAGE),
                    "/click-reload" => respond(&mut socket, html, CLICK_RELOAD_PAGE),
                    _ => respond(&mut socket, html, "<!doctype html><title>404</title>"),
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
        let base = std::env::temp_dir().join(format!("pr-scriptnav-{name}-{}-{id}", std::process::id()));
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

/// The engines this host can run: WebKit exists on macOS only (Linux CI runs Chromium alone).
fn engines() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        &["chromium", "webkit"]
    } else {
        &["chromium"]
    }
}

/// Every title passed on every engine of the host, and nothing else ran. Lists every failure.
fn assert_passed_on_every_engine(report: &Value, titles: &[String]) {
    let tests = report["tests"].as_array().expect("tests array");
    let mut failures = Vec::new();
    for title in titles {
        for &engine in engines() {
            match tests.iter().find(|t| t["title"] == title.as_str() && t["engine"] == engine) {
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

/// Each action must return well before its timeout (navigation 15 s, action 5 s): the page is
/// ready in milliseconds, so 2 s leaves plenty of headroom on a loaded CI host.
const SPEC: &str = r#"import { test, expect } from '@crewkit/playright';
const B = '__BASE__';

async function timed(action: () => Promise<unknown>): Promise<number> {
  const start = Date.now();
  await action();
  return Date.now() - start;
}

for (const settleMode of ['smart', 'load'] as const) {
  test.describe(settleMode, () => {
    test.use({ settleMode });

    test(`${settleMode} goto a page that redirects with location.replace after a fetch`, async ({ page }) => {
      const ms = await timed(() => page.goto(B + '/js-redirect'));
      await expect(page).toHaveURL(/\/plain$/);
      expect(ms).toBeLessThan(3000);
    });

    test(`${settleMode} click a button that redirects with location.assign after a fetch`, async ({ page }) => {
      await page.goto(B + '/click-redirect');
      const ms = await timed(() => page.getByRole('button', { name: 'Go' }).click());
      await expect(page).toHaveURL(/\/plain$/);
      await expect(page.locator('h1')).toHaveText('Plain');
      expect(ms).toBeLessThan(3000);
    });

    test(`${settleMode} click a button that posts then reloads`, async ({ page }) => {
      await page.goto(B + '/click-reload');
      await page.evaluate(() => { (window as any).beforeReload = true; });
      const ms = await timed(() => page.getByRole('button', { name: 'Sign out' }).click());
      await expect(page.getByRole('button', { name: 'Sign out' })).toBeVisible();
      expect(await page.evaluate(() => (window as any).beforeReload ?? null)).toBeNull();
      expect(ms).toBeLessThan(3000);
    });
  });
}
"#;

#[test]
fn test_script_started_navigation_does_not_wait_out_the_timeout() {
    let base = start_server();
    let env = RunnerEnv::new("redirect");
    env.write("tests/redirect.spec.ts", &SPEC.replace("__BASE__", &base));
    let report = env.test_json(&[]);
    let titles: Vec<String> = ["smart", "load"]
        .iter()
        .flat_map(|m| {
            [
                format!("{m} goto a page that redirects with location.replace after a fetch"),
                format!("{m} click a button that redirects with location.assign after a fetch"),
                format!("{m} click a button that posts then reloads"),
            ]
        })
        .collect();
    assert_passed_on_every_engine(&report, &titles);
}
