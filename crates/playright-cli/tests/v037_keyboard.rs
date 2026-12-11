//! `keyboard.press` sends the key codes Chromium acts on (issue #21): `Shift+F10` and the
//! `ContextMenu` key open the page's context menu (`contextmenu` event), as in Playwright.
//!
//! Chromium only, and not on macOS: Blink ignores Shift+F10 there
//! (`WebFrameWidgetImpl::HandleKeyEvent`), so Playwright fires no `contextmenu` for it either.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.
#![cfg(not(target_os = "macos"))]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};

use serde_json::Value;

const PAGE: &str = r#"<!doctype html><input type="checkbox" id="c"><pre id="log"></pre>
<script>
  const log = [];
  const w = (s) => { log.push(s); document.getElementById("log").textContent = log.join(","); };
  document.addEventListener("keydown", (e) => w("keydown:" + e.key + (e.shiftKey ? "+shift" : "")), true);
  document.addEventListener("contextmenu", (e) => { w("contextmenu"); e.preventDefault(); }, true);
</script>"#;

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
                let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                let (status, ctype, body) = match path.as_str() {
                    "/" => ("200 OK", "text/html; charset=utf-8", PAGE),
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
    fn new(name: &str, base: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("pr-v037kb-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let runtime_dir = dir.join("runtime");
        let project_dir = dir.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        let env = Self { runtime_dir, project_dir };
        env.write(
            "playright.config.ts",
            &format!(
                "import {{ defineConfig }} from '@crewkit/playright';\n\
                 export default defineConfig({{\n  testDir: './tests',\n  workers: 1,\n  \
                 use: {{ engine: 'chromium', baseURL: '{base}' }},\n}});\n"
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
                "no JSON report for {args:?}:\n{}{}",
                stdout,
                String::from_utf8_lossy(&out.stderr)
            )
        });
        serde_json::from_str(&stdout[start..]).unwrap_or_else(|e| panic!("bad JSON report for {args:?}: {e}\n{stdout}"))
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

const SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

const readLog = async (page: any) => ((await page.locator('#log').textContent()) ?? '').split(',');

// The reproduction of issue #21. Playwright also logs a `keydown:Shift` first: `press` does not
// send the modifier keys of a chord as their own events yet, a separate parity gap.
test('Shift+F10 and the ContextMenu key fire contextmenu', async ({ page }) => {
  await page.goto('/');
  await page.locator('#c').focus();
  await page.keyboard.press('Shift+F10');
  await page.keyboard.press('ContextMenu');
  expect(await readLog(page)).toEqual(['keydown:F10+shift', 'contextmenu', 'keydown:ContextMenu', 'contextmenu']);
});

test('locator.press opens the context menu too', async ({ page }) => {
  await page.goto('/');
  await page.locator('#c').press('Shift+F10');
  expect((await readLog(page)).filter((e) => e === 'contextmenu')).toHaveLength(1);
});

// Only the exact chords open the menu, as with a real keyboard.
test('F10 alone and Control+ContextMenu do not', async ({ page }) => {
  await page.goto('/');
  await page.locator('#c').focus();
  await page.keyboard.press('F10');
  await page.keyboard.press('Control+ContextMenu');
  expect(await readLog(page)).toEqual(['keydown:F10', 'keydown:ContextMenu']);
});
"#;

#[test]
fn test_v037_keyboard_context_menu() {
    let base = start_server();
    let env = RunnerEnv::new("ctxmenu", &base);
    env.write("tests/contextmenu.spec.ts", SPEC);
    let report = env.test_json(&["tests/contextmenu.spec.ts"]);
    let tests = report["tests"].as_array().expect("tests array");
    for title in [
        "Shift+F10 and the ContextMenu key fire contextmenu",
        "locator.press opens the context menu too",
        "F10 alone and Control+ContextMenu do not",
    ] {
        let r = tests
            .iter()
            .find(|t| t["title"] == title)
            .unwrap_or_else(|| panic!("no result titled {title:?} in {report:#}"));
        assert_eq!(r["status"], "passed", "{title}: {r:#}");
    }
    assert_eq!(tests.len(), 3, "unexpected test count in {report:#}");
}
