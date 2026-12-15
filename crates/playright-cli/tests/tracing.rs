//! `use.trace`, `context.tracing`, `trace.zip` recording, and `playright show-trace` (issue #65).
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as StdCommand, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

const ZIP_MAGIC: [u8; 4] = [0x50, 0x4B, 0x03, 0x04];

const PROJECTS: &[&str] = if cfg!(target_os = "macos") {
    &["chromium", "webkit"]
} else {
    &["chromium"]
};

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
                let path = head
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .split('?')
                    .next()
                    .unwrap_or("/")
                    .to_string();
                let (status, ctype, body) = match path.as_str() {
                    "/page" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "<!doctype html><html><head><title>Trace Page</title>\
                         <style>body{margin:0;background:#162447;color:#fff;font-family:sans-serif;padding:24px}</style>\
                         </head><body><h1 id='title'>Trace Test</h1>\
                         <input id='name' type='text' value='' />\
                         <button id='btn' onclick=\"console.log('button-clicked');document.getElementById('title').textContent='Clicked!'\">Click Me</button>\
                         </body></html>",
                    ),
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
    fn new(name: &str, base: &str, extra_config: &str, extra_use: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("pr-trace-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let runtime_dir = dir.join("runtime");
        let project_dir = dir.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        let env = Self {
            runtime_dir,
            project_dir,
        };
        let use_block = if extra_use.is_empty() {
            format!("baseURL: '{base}'")
        } else {
            format!("baseURL: '{base}', {extra_use}")
        };
        let cfg_extra = if extra_config.is_empty() {
            String::new()
        } else {
            format!("  {extra_config},\n")
        };
        env.write(
            "playright.config.ts",
            &format!(
                "import {{ defineConfig }} from '@crewkit/playright';\n\
                 export default defineConfig({{\n  testDir: './tests',\n  workers: 1,\n\
                 {cfg_extra}  use: {{ {use_block} }},\n  projects: [\n{projects}  ],\n}});\n",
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
        self.command(args)
            .output()
            .expect("failed to execute playright")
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

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn find_trace_zips(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if !root.is_dir() {
        return out;
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().and_then(|n| n.to_str()) == Some("trace.zip") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn http_get_raw(addr: &str, req_path: &str) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).expect("connect to show-trace server");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let req = format!("GET {req_path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP header separator");
    let headers = String::from_utf8_lossy(&raw[..sep]).to_string();
    let status = headers
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let body = raw[sep + 4..].to_vec();
    (status, headers, body)
}

fn spawn_show_trace(env: &RunnerEnv, trace_zip: &Path) -> (ChildGuard, String) {
    let mut cmd = env.command(&[
        "show-trace",
        trace_zip.to_str().unwrap(),
        "--host",
        "127.0.0.1",
        "--port",
        "0",
        "--no-open",
    ]);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn playright show-trace");
    let stdout = child.stdout.take().expect("stdout pipe");
    let mut reader = BufReader::new(stdout);
    let mut addr = None;
    let mut line = String::new();
    for _ in 0..20 {
        line.clear();
        let n = reader.read_line(&mut line).unwrap_or(0);
        if n == 0 {
            break;
        }
        if let Some(pos) = line.find("http://127.0.0.1:") {
            let rest = &line[pos + "http://".len()..];
            let host_port = rest
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == ':')
                .collect::<String>()
                .trim_end_matches('.')
                .to_string();
            if !host_port.is_empty() {
                addr = Some(host_port);
                break;
            }
        }
    }
    let addr = addr.expect("show-trace did not print bound http://127.0.0.1:<port>");
    (ChildGuard(child), addr)
}

#[test]
fn context_tracing_start_stop_chunks_groups_and_show_trace() {
    let base = start_server();
    let env = RunnerEnv::new("manual-api", &base, "", "");
    env.write(
        "tests/tracing_api.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';
import fs from 'node:fs';

test('records chunks and groups', async ({ page, context }, testInfo) => {
  const chunk1 = testInfo.outputPath('chunk1.zip');
  const chunk2 = testInfo.outputPath('chunk2.zip');

  await context.tracing.start({
    title: 'Manual Trace Demo',
    screenshots: true,
    snapshots: true,
    sources: true,
  });

  await context.tracing.group('Interact with page');
  await page.goto('/page');
  await page.locator('#name').fill('PlayRight');
  await page.locator('#btn').click();
  await expect(page.locator('#title')).toHaveText('Clicked!');
  await context.tracing.groupEnd();

  await context.tracing.stopChunk({ path: chunk1 });
  expect(fs.existsSync(chunk1)).toBe(true);

  await context.tracing.startChunk({ title: 'Second Chunk' });
  await page.reload();
  await context.tracing.stop({ path: chunk2 });
  expect(fs.existsSync(chunk2)).toBe(true);
});
"#,
    );

    let report = env.test_json(&[]);
    assert_eq!(report["stats"]["failed"].as_u64(), Some(0), "report: {report}");
    assert_eq!(
        report["stats"]["passed"].as_u64(),
        Some(PROJECTS.len() as u64),
        "report: {report}"
    );

    // Find generated chunk1.zip for Chromium (and WebKit on macOS) and inspect via `show-trace`.
    let results_dir = env.project_dir.join("test-results");
    let mut chunk1_paths = Vec::new();
    for entry in std::fs::read_dir(&results_dir).unwrap().flatten() {
        let candidate = entry.path().join("chunk1.zip");
        if candidate.is_file() {
            chunk1_paths.push(candidate);
        }
    }
    assert_eq!(
        chunk1_paths.len(),
        PROJECTS.len(),
        "expected chunk1.zip for every project"
    );

    for chunk1 in &chunk1_paths {
        let bytes = std::fs::read(chunk1).unwrap();
        assert!(bytes.starts_with(&ZIP_MAGIC), "chunk1.zip must be a valid ZIP");

        let (_guard, addr) = spawn_show_trace(&env, chunk1);

        // 1. HTML viewer
        let (status, headers, body) = http_get_raw(&addr, "/");
        assert_eq!(status, 200);
        assert!(headers.to_ascii_lowercase().contains("text/html"));
        let html = String::from_utf8_lossy(&body);
        assert!(html.contains("PlayRight Trace Viewer"));
        assert!(!html.contains("innerHTML"));

        // 2. Parsed JSON payload
        let (status, _, body) = http_get_raw(&addr, "/trace.json");
        assert_eq!(status, 200);
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["metadata"]["version"].as_u64(), Some(7));
        assert_eq!(
            parsed["metadata"]["title"].as_str(),
            Some("Manual Trace Demo")
        );

        let actions = parsed["actions"].as_array().unwrap();
        let api_names: Vec<&str> = actions
            .iter()
            .filter_map(|a| a["apiName"].as_str())
            .collect();
        assert!(
            api_names.contains(&"page.goto"),
            "missing page.goto in {api_names:?}"
        );
        assert!(
            api_names.contains(&"locator.click"),
            "missing locator.click in {api_names:?}"
        );
        assert!(
            api_names.contains(&"locator.fill"),
            "missing locator.fill in {api_names:?}"
        );
        assert!(
            api_names.contains(&"Interact with page"),
            "missing tracing group in {api_names:?}"
        );

        let console = parsed["console"].as_array().unwrap();
        assert!(
            console
                .iter()
                .any(|c| c["text"].as_str().is_some_and(|t| t.contains("button-clicked"))),
            "missing console message in {console:?}"
        );

        let snapshots = parsed["snapshots"].as_array().unwrap();
        assert!(!snapshots.is_empty(), "expected frame snapshots in trace");

        let frames = parsed["frames"].as_array().unwrap();
        assert!(!frames.is_empty(), "expected screencast frames in trace");
        let res_url = frames[0]["resourceUrl"].as_str().unwrap();

        // 3. Sandboxed resource endpoint
        let (status, headers, img_bytes) = http_get_raw(&addr, res_url);
        assert_eq!(status, 200);
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("content-security-policy: sandbox"),
            "resource must send CSP: sandbox, got headers: {headers}"
        );
        assert!(!img_bytes.is_empty());

        // 4. Zip-slip / path traversal rejected
        let (status, _, _) = http_get_raw(&addr, "/resources/../trace.trace");
        assert_eq!(status, 404);
    }
}

#[test]
fn use_trace_retain_on_failure_and_on() {
    let base = start_server();
    let env = RunnerEnv::new("retain", &base, "", "trace: 'retain-on-failure'");
    env.write(
        "tests/retain.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';

test('passing test discards trace', async ({ page }) => {
  await page.goto('/page');
  await expect(page.locator('#title')).toHaveText('Trace Test');
});

test('failing test retains trace', async ({ page }) => {
  await page.goto('/page');
  await expect(page.locator('#title')).toHaveText('Wrong Title', { timeout: 500 });
});
"#,
    );

    let report = env.test_json(&[]);
    assert_eq!(
        report["stats"]["passed"].as_u64(),
        Some(PROJECTS.len() as u64),
        "report: {report}"
    );
    assert_eq!(
        report["stats"]["failed"].as_u64(),
        Some(PROJECTS.len() as u64),
        "report: {report}"
    );

    let traces = find_trace_zips(&env.project_dir.join("test-results"));
    assert_eq!(
        traces.len(),
        PROJECTS.len(),
        "only failing tests should retain trace.zip, found: {traces:?}"
    );
    for t in &traces {
        let bytes = std::fs::read(t).unwrap();
        assert!(bytes.starts_with(&ZIP_MAGIC));
    }

    // Verify JSON report attaches `trace` only on failed tests.
    let results = report["tests"].as_array().unwrap();
    for r in results {
        let status = r["status"].as_str().unwrap_or("");
        let has_trace_att = r["attachments"]
            .as_array()
            .is_some_and(|atts| atts.iter().any(|a| a["name"].as_str() == Some("trace")));
        if status == "failed" {
            assert!(has_trace_att, "failed test missing trace attachment: {r}");
        } else {
            assert!(!has_trace_att, "passed test should not attach trace: {r}");
        }
    }
}

#[test]
fn use_trace_on_first_retry() {
    let base = start_server();
    let env = RunnerEnv::new("retry", &base, "retries: 1", "trace: 'on-first-retry'");
    env.write(
        "tests/retry.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';

test('flaky test gets trace on retry', async ({ page }, testInfo) => {
  await page.goto('/page');
  if (testInfo.retry === 0) {
    expect(1).toBe(2);
  }
  await expect(page.locator('#title')).toHaveText('Trace Test');
});
"#,
    );

    let report = env.test_json(&[]);
    assert_eq!(report["stats"]["failed"].as_u64(), Some(0), "report: {report}");
    assert_eq!(
        report["stats"]["passed"].as_u64(),
        Some(PROJECTS.len() as u64),
        "report: {report}"
    );

    let traces = find_trace_zips(&env.project_dir.join("test-results"));
    assert_eq!(
        traces.len(),
        PROJECTS.len(),
        "expected one trace.zip per project on retry 1, found: {traces:?}"
    );
}
