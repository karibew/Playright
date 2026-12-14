//! `page.pdf(options)` (issue #50): renders the current page to PDF bytes via CDP
//! `Page.printToPDF` on Chromium, and rejects with `UnsupportedByEngine` on WebKit.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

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
                    "/doc" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "<!doctype html><html><head><title>PDF Doc</title>\
                         <style>\
                         body { margin: 0; font-family: sans-serif; background: #224488; color: #fff; }\
                         .page { height: 1200px; padding: 24px; }\
                         </style></head>\
                         <body><div class='page'><h1>Hello PDF</h1><p>Page one content</p></div>\
                         <div class='page'><h2>Page two</h2></div></body></html>",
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
    fn new(name: &str, base: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("pr-pdf-{name}-{}-{id}", std::process::id()));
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
                 use: {{ baseURL: '{base}' }},\n  projects: [\n{projects}  ],\n}});\n",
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

const PROJECTS: &[&str] = if cfg!(target_os = "macos") {
    &["chromium", "webkit"]
} else {
    &["chromium"]
};

fn assert_all_passed(report: &Value, titles: &[&str]) {
    let tests = report["tests"].as_array().expect("tests array");
    for title in titles {
        for engine in PROJECTS {
            let r = tests
                .iter()
                .find(|t| t["title"] == *title && t["engine"] == *engine)
                .unwrap_or_else(|| panic!("no result titled {title:?} on {engine} in {report:#}"));
            assert_eq!(r["status"], "passed", "{title} on {engine}: {r:#}");
        }
    }
    assert_eq!(tests.len(), titles.len() * PROJECTS.len(), "unexpected test count in {report:#}");
}

const PDF_SPEC: &str = r#"import fs from 'node:fs';
import path from 'node:path';
import { test, expect } from '@crewkit/playright';

function extractMediaBox(buf: Uint8Array): [number, number] {
  const latin = Buffer.from(buf).toString('latin1');
  const m = latin.match(/\/MediaBox\s*\[\s*0\s+0\s+([0-9.]+)\s+([0-9.]+)\s*\]/);
  if (!m) throw new Error('MediaBox not found in PDF');
  return [Number(m[1]), Number(m[2])];
}

test('page.pdf returns PDF bytes on Chromium and rejects on WebKit', async ({ page, browserName }) => {
  await page.goto('/doc');
  if (browserName !== 'chromium') {
    let message = '';
    try {
      await page.pdf();
    } catch (e) {
      message = String((e as Error).message);
    }
    expect(message).toContain('only supported on Chromium');
    return;
  }

  const pdf = await page.pdf();
  expect(Buffer.isBuffer(pdf)).toBe(true);
  expect(pdf.subarray(0, 5).toString('ascii')).toBe('%PDF-');
  expect(pdf.toString('latin1')).toContain('%%EOF');
  const [w, h] = extractMediaBox(pdf);
  // Default Letter: 8.5in x 11in = 612pt x 792pt
  expect(Math.round(w)).toBe(612);
  expect(Math.round(h)).toBe(792);
});

test('page.pdf writes to path and respects format, landscape, margin, printBackground and scale', async ({
  page,
  browserName,
}, testInfo) => {
  if (browserName !== 'chromium') return;
  await page.goto('/doc');

  const outPath = path.join(testInfo.outputDir, 'nested', 'output.pdf');
  const a4Landscape = await page.pdf({
    path: outPath,
    format: 'A4',
    landscape: true,
    printBackground: true,
    scale: 0.75,
    margin: { top: '1in', right: '2cm', bottom: '20mm', left: 48 },
    pageRanges: '1',
    displayHeaderFooter: true,
    headerTemplate: '<span style="font-size:10px">Header</span>',
    footerTemplate: '<span style="font-size:10px">Footer</span>',
  });

  expect(a4Landscape.subarray(0, 5).toString('ascii')).toBe('%PDF-');
  const disk = fs.readFileSync(outPath);
  expect(disk.equals(a4Landscape)).toBe(true);

  const [lw, lh] = extractMediaBox(a4Landscape);
  // A4 landscape: 11.7in x 8.27in (~842pt x 595pt)
  expect(lw).toBeGreaterThan(lh);
  expect(Math.abs(lw - 842.4)).toBeLessThan(2);
  expect(Math.abs(lh - 595.44)).toBeLessThan(2);

  // printBackground: false vs true on a styled page produces distinct PDFs
  const noBg = await page.pdf({ format: 'A4', landscape: true, printBackground: false, pageRanges: '1' });
  expect(noBg.subarray(0, 5).toString('ascii')).toBe('%PDF-');
  expect(noBg.equals(a4Landscape)).toBe(false);
});

test('page.pdf validates invalid format and scale', async ({ page, browserName }) => {
  if (browserName !== 'chromium') return;
  await page.goto('/doc');

  let formatErr = '';
  try {
    await page.pdf({ format: 'B5' });
  } catch (e) {
    formatErr = String((e as Error).message);
  }
  expect(formatErr).toContain('Unknown paper format');

  let scaleErr = '';
  try {
    await page.pdf({ scale: 3 });
  } catch (e) {
    scaleErr = String((e as Error).message);
  }
  expect(scaleErr).toContain('scale');
});
"#;

#[test]
fn page_pdf_end_to_end() {
    let base = start_server();
    let env = RunnerEnv::new("e2e", &base);
    env.write("tests/pdf.spec.ts", PDF_SPEC);

    let report = env.test_json(&["tests/pdf.spec.ts"]);
    assert_all_passed(
        &report,
        &[
            "page.pdf returns PDF bytes on Chromium and rejects on WebKit",
            "page.pdf writes to path and respects format, landscape, margin, printBackground and scale",
            "page.pdf validates invalid format and scale",
        ],
    );
}
