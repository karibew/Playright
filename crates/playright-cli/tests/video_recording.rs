//! `use.video` and `page.video()` (issue #66): Playwright-compatible dual-engine
//! video recording for Chromium (CDP screencast) and WebKit (periodic snapshot capture),
//! with FFmpeg VP8 `.webm` encoding and pure-Rust EBML/WebM fallback.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

const EBML_MAGIC: [u8; 4] = [0x1A, 0x45, 0xDF, 0xA3];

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
                        "<!doctype html><html><head><title>Video Page</title>\
                         <style>body{margin:0;background:#1e3a5f;color:#fff;font-family:sans-serif;padding:24px}</style>\
                         </head><body><h1 id='title'>Video Recording Test</h1>\
                         <button id='btn' onclick=\"document.getElementById('title').textContent='Clicked!'\">Click Me</button>\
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
    fn new(name: &str, base: &str, extra_use: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("pr-video-{name}-{}-{id}", std::process::id()));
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
        env.write(
            "playright.config.ts",
            &format!(
                "import {{ defineConfig }} from '@crewkit/playright';\n\
                 export default defineConfig({{\n  testDir: './tests',\n  workers: 1,\n  \
                 use: {{ {use_block} }},\n  projects: [\n{projects}  ],\n}});\n",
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

fn find_webm_files(root: &Path) -> Vec<PathBuf> {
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
            } else if p.extension().and_then(|e| e.to_str()) == Some("webm") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn assert_valid_webm(path: &Path) {
    let bytes = std::fs::read(path)
        .unwrap_or_else(|e| panic!("failed to read video {}: {e}", path.display()));
    assert!(
        bytes.len() >= 32,
        "video {} is unexpectedly small ({} bytes)",
        path.display(),
        bytes.len()
    );
    assert_eq!(
        &bytes[..4],
        &EBML_MAGIC,
        "video {} missing EBML/WebM magic header",
        path.display()
    );
}

#[test]
fn video_use_on_and_html_report_attachment_dual_engine() {
    let base = start_server();
    let env = RunnerEnv::new("use-on", &base, "video: 'on'");
    env.write(
        "tests/video-on.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';

test('records video when use.video is on', async ({ page }) => {
  expect(page.video()).not.toBeNull();
  await page.goto('/page');
  await page.locator('#btn').click();
  await expect(page.locator('#title')).toHaveText('Clicked!');
});
"#,
    );

    let out = env.run(&["test", "--reporter", "html"]);
    assert!(
        out.status.success(),
        "playright test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let results_videos = find_webm_files(&env.project_dir.join("test-results"));
    assert_eq!(
        results_videos.len(),
        PROJECTS.len(),
        "expected one .webm per project in test-results, got {results_videos:?}"
    );
    for vp in &results_videos {
        assert_valid_webm(vp);
    }

    let report_data_videos = find_webm_files(&env.project_dir.join("playwright-report/data"));
    assert!(
        !report_data_videos.is_empty(),
        "expected HTML reporter to copy video attachment into playwright-report/data/"
    );
    for vp in &report_data_videos {
        assert_valid_webm(vp);
    }
}

#[test]
fn video_retain_on_failure_deletes_on_pass_and_keeps_on_fail() {
    let base = start_server();
    let env = RunnerEnv::new("retain-fail", &base, "video: 'retain-on-failure'");
    env.write(
        "tests/retain.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';

test('passing test discards video', async ({ page }) => {
  expect(page.video()).not.toBeNull();
  await page.goto('/page');
  await expect(page.locator('#title')).toHaveText('Video Recording Test');
});

test('failing test retains video', async ({ page }) => {
  expect(page.video()).not.toBeNull();
  await page.goto('/page');
  await expect(page.locator('#title')).toHaveText('Never Matches', { timeout: 500 });
});
"#,
    );

    let report = env.test_json(&[]);
    assert_eq!(report["stats"]["passed"], PROJECTS.len());
    assert_eq!(report["stats"]["failed"], PROJECTS.len());

    let all_videos = find_webm_files(&env.project_dir.join("test-results"));
    assert_eq!(
        all_videos.len(),
        PROJECTS.len(),
        "expected only failing tests to retain videos, got {all_videos:?}"
    );
    for vp in &all_videos {
        let s = vp.to_string_lossy();
        assert!(
            s.contains("failing-test-retains-video"),
            "unexpected retained video path: {s}"
        );
        assert_valid_webm(vp);
    }
}

#[test]
fn context_record_video_path_save_as_and_delete_dual_engine() {
    let base = start_server();
    let env = RunnerEnv::new("context-api", &base, "video: 'off'");
    env.write(
        "tests/context-video.spec.ts",
        r#"
import fs from 'node:fs';
import path from 'node:path';
import { test, expect } from '@crewkit/playright';

test('newContext recordVideo, path, saveAs, delete, and off returns null', async ({
  page,
  browser,
}, testInfo) => {
  // Default page with video: 'off' has no video.
  expect(page.video()).toBeNull();

  const videoDir = testInfo.outputPath('custom-videos');
  const ctx = await browser.newContext({
    recordVideo: {
      dir: videoDir,
      size: { width: 640, height: 360 },
    },
  });
  const recPage = await ctx.newPage();
  const video = recPage.video();
  expect(video).not.toBeNull();

  await recPage.goto('/page');
  await recPage.locator('#btn').click();
  await expect(recPage.locator('#title')).toHaveText('Clicked!');
  await recPage.close();

  const savedPath = await video!.path();
  expect(path.isAbsolute(savedPath)).toBe(true);
  expect(savedPath.startsWith(path.resolve(videoDir))).toBe(true);
  expect(savedPath.endsWith('.webm')).toBe(true);
  expect(fs.existsSync(savedPath)).toBe(true);
  const raw = fs.readFileSync(savedPath);
  expect(raw.length).toBeGreaterThan(32);
  // EBML/WebM magic bytes: 1A 45 DF A3
  expect(raw[0]).toBe(0x1a);
  expect(raw[1]).toBe(0x45);
  expect(raw[2]).toBe(0xdf);
  expect(raw[3]).toBe(0xa3);

  const exportedPath = testInfo.outputPath('exported', 'nested', 'recording.webm');
  await video!.saveAs(exportedPath);
  expect(fs.existsSync(exportedPath)).toBe(true);
  expect(fs.readFileSync(exportedPath).equals(raw)).toBe(true);

  await video!.delete();
  expect(fs.existsSync(savedPath)).toBe(false);
  // Exported copy stays intact after original is deleted.
  expect(fs.existsSync(exportedPath)).toBe(true);

  await ctx.close();
});
"#,
    );

    let report = env.test_json(&[]);
    assert_eq!(
        report["stats"]["failed"], 0,
        "unexpected failure: {report:#}"
    );
    assert_eq!(report["stats"]["passed"], PROJECTS.len());
}
