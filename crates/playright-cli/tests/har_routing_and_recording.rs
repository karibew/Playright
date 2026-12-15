//! Acceptance tests for GitHub issue #53: `page.routeFromHAR()`,
//! `context.routeFromHAR()`, `browser.newContext({ recordHar })`, and
//! `use.recordHar` across Chromium and WebKit.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

const PAGE: &str = r##"<!doctype html>
<html>
<head>
  <meta charset="utf-8">
  <title>HAR Routing &amp; Recording</title>
</head>
<body>
  <h1 id="heading">HAR Test Page</h1>
</body>
</html>"##;

fn respond(socket: &mut std::net::TcpStream, status: &str, content_type: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(resp.as_bytes());
}

fn respond_redirect(socket: &mut std::net::TcpStream, location: &str) {
    let resp = format!(
        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let _ = socket.write_all(resp.as_bytes());
}

fn read_http_request(socket: &mut std::net::TcpStream) -> Option<(String, String, String)> {
    let mut data = Vec::new();
    let mut buf = [0u8; 8192];
    let header_end;
    loop {
        let Ok(n) = socket.read(&mut buf) else {
            return None;
        };
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&buf[..n]);
        if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }
    let head = String::from_utf8_lossy(&data[..header_end]).to_string();
    let content_length = head
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.eq_ignore_ascii_case("content-length") {
                v.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while data.len() < header_end + content_length {
        let Ok(n) = socket.read(&mut buf) else {
            break;
        };
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
    }
    let first_line = head.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let raw_target = parts.next().unwrap_or("/").to_string();
    let body = String::from_utf8_lossy(&data[header_end..header_end + content_length]).to_string();
    Some((method, raw_target, body))
}

fn start_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let counter = Arc::new(AtomicU64::new(1));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { continue };
            let counter = Arc::clone(&counter);
            std::thread::spawn(move || {
                let Some((method, raw_target, body)) = read_http_request(&mut socket) else {
                    return;
                };
                let (path, query) = raw_target
                    .split_once('?')
                    .map(|(p, q)| (p, q))
                    .unwrap_or((raw_target.as_str(), ""));
                match (method.as_str(), path) {
                    ("GET", "/") => respond(&mut socket, "200 OK", "text/html; charset=utf-8", PAGE),
                    ("GET", "/api/live") => {
                        let n = counter.fetch_add(1, Ordering::SeqCst);
                        let payload = format!(r#"{{"source":"live","counter":{n}}}"#);
                        respond(&mut socket, "200 OK", "application/json", &payload);
                    }
                    ("POST", "/api/echo") => {
                        let escaped = serde_json::to_string(&body).unwrap_or_else(|_| "\"\"".into());
                        let payload = format!(r#"{{"echo":{escaped}}}"#);
                        respond(&mut socket, "200 OK", "application/json", &payload);
                    }
                    ("GET", "/api/query") => {
                        let escaped = serde_json::to_string(query).unwrap_or_else(|_| "\"\"".into());
                        let payload = format!(r#"{{"query":{escaped}}}"#);
                        respond(&mut socket, "200 OK", "application/json", &payload);
                    }
                    ("GET", "/api/redirect") => respond_redirect(&mut socket, "/api/final"),
                    ("GET", "/api/final") => {
                        respond(&mut socket, "200 OK", "application/json", r#"{"landed":true}"#);
                    }
                    ("GET", "/api/other") => {
                        respond(&mut socket, "200 OK", "application/json", r#"{"other":"live"}"#);
                    }
                    (_, "/favicon.ico") => {
                        respond(&mut socket, "204 No Content", "image/x-icon", "");
                    }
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

impl RunnerEnv {
    fn new(name: &str, base: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pr-har-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let runtime_dir = dir.join("runtime");
        let project_dir = dir.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        let env = Self {
            runtime_dir,
            project_dir,
        };
        let projects: String = engines()
            .iter()
            .map(|e| format!("    {{ name: '{e}', use: {{ engine: '{e}', baseURL: '{base}' }} }},\n"))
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

fn engines() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        &["chromium", "webkit"]
    } else {
        &["chromium"]
    }
}

fn assert_passed_on_all_engines(report: &Value, titles: &[&str]) {
    let tests = report["tests"].as_array().expect("tests array");
    let mut failures = Vec::new();
    for title in titles {
        for &engine in engines() {
            match tests
                .iter()
                .find(|t| t["title"] == *title && t["engine"] == engine)
            {
                None => failures.push(format!("{title} on {engine}: no result")),
                Some(r) if r["status"] != "passed" => failures.push(format!(
                    "{title} on {engine}: {} ({})",
                    r["status"],
                    r["errorMessage"]
                        .as_str()
                        .unwrap_or("")
                        .lines()
                        .take(5)
                        .collect::<Vec<_>>()
                        .join(" | ")
                )),
                Some(_) => {}
            }
        }
    }
    assert!(failures.is_empty(), "FAILED:\n{}", failures.join("\n"));
    assert_eq!(
        tests.len(),
        titles.len() * engines().len(),
        "unexpected test count in {report:#}"
    );
}

const HAR_REPLAY_SPEC: &str = r##"import fs from 'node:fs';
import { test, expect } from '@crewkit/playright';

test('replay from .har JSON with query params, POST body, sequential replay, redirects, and header stripping', async ({ page, baseURL }, testInfo) => {
  const origin = baseURL!;
  const harPath = testInfo.outputPath('replay.har');
  const har = {
    log: {
      version: '1.2',
      creator: { name: 'test', version: '1.0' },
      entries: [
        {
          startedDateTime: '2026-01-01T00:00:00.000Z',
          time: 1,
          request: {
            method: 'GET',
            url: `${origin}/api/query?a=1&b=2`,
            httpVersion: 'HTTP/1.1',
            cookies: [],
            headers: [],
            queryString: [
              { name: 'a', value: '1' },
              { name: 'b', value: '2' },
            ],
            headersSize: -1,
            bodySize: -1,
          },
          response: {
            status: 200,
            statusText: 'OK',
            httpVersion: 'HTTP/1.1',
            cookies: [],
            headers: [
              { name: 'content-type', value: 'application/json' },
              { name: 'content-encoding', value: 'gzip' },
              { name: 'x-har-header', value: 'from-har' },
            ],
            content: {
              size: 18,
              mimeType: 'application/json',
              text: JSON.stringify({ fromHar: true, q: 'ab' }),
            },
            redirectURL: '',
            headersSize: -1,
            bodySize: -1,
          },
          cache: {},
          timings: { send: -1, wait: -1, receive: -1 },
        },
        {
          startedDateTime: '2026-01-01T00:00:00.001Z',
          time: 1,
          request: {
            method: 'POST',
            url: `${origin}/api/echo`,
            httpVersion: 'HTTP/1.1',
            cookies: [],
            headers: [{ name: 'content-type', value: 'application/json' }],
            queryString: [],
            postData: { mimeType: 'application/json', text: '{"k":"one"}' },
            headersSize: -1,
            bodySize: 11,
          },
          response: {
            status: 201,
            statusText: 'Created',
            httpVersion: 'HTTP/1.1',
            cookies: [],
            headers: [{ name: 'content-type', value: 'application/json' }],
            content: { size: 15, mimeType: 'application/json', text: '{"matched":"one"}' },
            redirectURL: '',
            headersSize: -1,
            bodySize: -1,
          },
          cache: {},
          timings: { send: -1, wait: -1, receive: -1 },
        },
        {
          startedDateTime: '2026-01-01T00:00:00.002Z',
          time: 1,
          request: {
            method: 'POST',
            url: `${origin}/api/echo`,
            httpVersion: 'HTTP/1.1',
            cookies: [],
            headers: [{ name: 'content-type', value: 'application/json' }],
            queryString: [],
            postData: { mimeType: 'application/json', text: '{"k":"two"}' },
            headersSize: -1,
            bodySize: 11,
          },
          response: {
            status: 200,
            statusText: 'OK',
            httpVersion: 'HTTP/1.1',
            cookies: [],
            headers: [{ name: 'content-type', value: 'application/json' }],
            content: { size: 15, mimeType: 'application/json', text: '{"matched":"two"}' },
            redirectURL: '',
            headersSize: -1,
            bodySize: -1,
          },
          cache: {},
          timings: { send: -1, wait: -1, receive: -1 },
        },
        {
          startedDateTime: '2026-01-01T00:00:00.003Z',
          time: 1,
          request: {
            method: 'GET',
            url: `${origin}/api/seq`,
            httpVersion: 'HTTP/1.1',
            cookies: [],
            headers: [],
            queryString: [],
            headersSize: -1,
            bodySize: -1,
          },
          response: {
            status: 200,
            statusText: 'OK',
            httpVersion: 'HTTP/1.1',
            cookies: [],
            headers: [{ name: 'content-type', value: 'application/json' }],
            content: { size: 9, mimeType: 'application/json', text: '{"step":1}' },
            redirectURL: '',
            headersSize: -1,
            bodySize: -1,
          },
          cache: {},
          timings: { send: -1, wait: -1, receive: -1 },
        },
        {
          startedDateTime: '2026-01-01T00:00:00.004Z',
          time: 1,
          request: {
            method: 'GET',
            url: `${origin}/api/seq`,
            httpVersion: 'HTTP/1.1',
            cookies: [],
            headers: [],
            queryString: [],
            headersSize: -1,
            bodySize: -1,
          },
          response: {
            status: 200,
            statusText: 'OK',
            httpVersion: 'HTTP/1.1',
            cookies: [],
            headers: [{ name: 'content-type', value: 'application/json' }],
            content: { size: 9, mimeType: 'application/json', text: '{"step":2}' },
            redirectURL: '',
            headersSize: -1,
            bodySize: -1,
          },
          cache: {},
          timings: { send: -1, wait: -1, receive: -1 },
        },
        {
          startedDateTime: '2026-01-01T00:00:00.005Z',
          time: 1,
          request: {
            method: 'GET',
            url: `${origin}/api/old`,
            httpVersion: 'HTTP/1.1',
            cookies: [],
            headers: [],
            queryString: [],
            headersSize: -1,
            bodySize: -1,
          },
          response: {
            status: 302,
            statusText: 'Found',
            httpVersion: 'HTTP/1.1',
            cookies: [],
            headers: [{ name: 'location', value: '/api/new' }],
            content: { size: 0, mimeType: 'text/plain', text: '' },
            redirectURL: '/api/new',
            headersSize: -1,
            bodySize: -1,
          },
          cache: {},
          timings: { send: -1, wait: -1, receive: -1 },
        },
        {
          startedDateTime: '2026-01-01T00:00:00.006Z',
          time: 1,
          request: {
            method: 'GET',
            url: `${origin}/api/new`,
            httpVersion: 'HTTP/1.1',
            cookies: [],
            headers: [],
            queryString: [],
            headersSize: -1,
            bodySize: -1,
          },
          response: {
            status: 200,
            statusText: 'OK',
            httpVersion: 'HTTP/1.1',
            cookies: [],
            headers: [{ name: 'content-type', value: 'application/json' }],
            content: {
              size: 16,
              mimeType: 'application/json',
              text: Buffer.from('{"redirected":1}', 'utf8').toString('base64'),
              encoding: 'base64',
            },
            redirectURL: '',
            headersSize: -1,
            bodySize: -1,
          },
          cache: {},
          timings: { send: -1, wait: -1, receive: -1 },
        },
      ],
    },
  };
  fs.writeFileSync(harPath, JSON.stringify(har, null, 2));

  await page.goto('/');
  await page.routeFromHAR(harPath, { url: '**/api/**' });

  // Query parameter order-insensitive match + hop-by-hop content-encoding stripped
  const qRes = await page.evaluate(async () => {
    const r = await fetch('/api/query?b=2&a=1');
    return { status: r.status, hdr: r.headers.get('x-har-header'), body: await r.json() };
  });
  expect(qRes.status).toBe(200);
  expect(qRes.hdr).toBe('from-har');
  expect(qRes.body).toEqual({ fromHar: true, q: 'ab' });

  // POST body differentiation
  const p1 = await page.evaluate(async () => {
    const r = await fetch('/api/echo', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ k: 'two' }),
    });
    return { status: r.status, body: await r.json() };
  });
  expect(p1.status).toBe(200);
  expect(p1.body).toEqual({ matched: 'two' });

  const p2 = await page.evaluate(async () => {
    const r = await fetch('/api/echo', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ k: 'one' }),
    });
    return { status: r.status, body: await r.json() };
  });
  expect(p2.status).toBe(201);
  expect(p2.body).toEqual({ matched: 'one' });

  // Sequential replay: 1 -> 2 -> 2
  const seq = await page.evaluate(async () => {
    const a = await (await fetch('/api/seq')).json();
    const b = await (await fetch('/api/seq')).json();
    const c = await (await fetch('/api/seq')).json();
    return [a.step, b.step, c.step];
  });
  expect(seq).toEqual([1, 2, 2]);

  // Redirect chain following + base64 body decoding
  const redir = await page.evaluate(async () => {
    const r = await fetch('/api/old');
    return await r.json();
  });
  expect(redir).toEqual({ redirected: 1 });
});

test('notFound abort vs fallback and url filter on page and context', async ({ page, context, baseURL }, testInfo) => {
  const origin = baseURL!;
  const harPath = testInfo.outputPath('partial.har');
  const har = {
    log: {
      version: '1.2',
      creator: { name: 'test', version: '1.0' },
      entries: [
        {
          startedDateTime: '2026-01-01T00:00:00.000Z',
          time: 1,
          request: {
            method: 'GET',
            url: `${origin}/api/live`,
            httpVersion: 'HTTP/1.1',
            cookies: [],
            headers: [],
            queryString: [],
            headersSize: -1,
            bodySize: -1,
          },
          response: {
            status: 200,
            statusText: 'OK',
            httpVersion: 'HTTP/1.1',
            cookies: [],
            headers: [{ name: 'content-type', value: 'application/json' }],
            content: { size: 22, mimeType: 'application/json', text: '{"source":"har","n":9}' },
            redirectURL: '',
            headersSize: -1,
            bodySize: -1,
          },
          cache: {},
          timings: { send: -1, wait: -1, receive: -1 },
        },
      ],
    },
  };
  fs.writeFileSync(harPath, JSON.stringify(har, null, 2));

  await page.goto('/');

  // Default notFound: 'abort' with RegExp url filter
  await page.routeFromHAR(harPath, { url: /\/api\/(live|missing)/ });
  const hit = await page.evaluate(async () => await (await fetch('/api/live')).json());
  expect(hit).toEqual({ source: 'har', n: 9 });

  // Unmatched URL inside filter aborts
  const aborted = await page.evaluate(async () => {
    try {
      await fetch('/api/missing');
      return false;
    } catch {
      return true;
    }
  });
  expect(aborted).toBe(true);

  // URL outside filter passes through to live server
  const untouched = await page.evaluate(async () => await (await fetch('/api/other')).json());
  expect(untouched).toEqual({ other: 'live' });

  // Switch to context.routeFromHAR with notFound: 'fallback'
  await page.unrouteAll();
  await context.routeFromHAR(harPath, { url: '**/api/**', notFound: 'fallback' });

  const fromHar = await page.evaluate(async () => await (await fetch('/api/live')).json());
  expect(fromHar).toEqual({ source: 'har', n: 9 });

  const fellBack = await page.evaluate(async () => await (await fetch('/api/other')).json());
  expect(fellBack).toEqual({ other: 'live' });
});
"##;

const HAR_UPDATE_SPEC: &str = r##"import fs from 'node:fs';
import { test, expect } from '@crewkit/playright';

test('page.routeFromHAR update: true records .har and replays offline', async ({ browser }, testInfo) => {
  const harPath = testInfo.outputPath('updated.har');

  // Phase 1: record live traffic via update: true
  const recCtx = await browser.newContext();
  const recPage = await recCtx.newPage();
  await recPage.goto('/');
  await recPage.routeFromHAR(harPath, { url: '**/api/**', update: true, updateMode: 'minimal' });

  const live1 = await recPage.evaluate(async () => await (await fetch('/api/live')).json());
  expect(live1.source).toBe('live');
  const echo1 = await recPage.evaluate(async () => {
    const r = await fetch('/api/echo', {
      method: 'POST',
      headers: { 'content-type': 'text/plain' },
      body: 'hello-har',
    });
    return await r.json();
  });
  expect(echo1).toEqual({ echo: 'hello-har' });
  await recPage.close();
  await recCtx.close();

  expect(fs.existsSync(harPath)).toBe(true);
  const parsed = JSON.parse(fs.readFileSync(harPath, 'utf8'));
  expect(parsed.log.version).toBe('1.2');
  expect(parsed.log.entries.length).toBe(2);

  // Phase 2: replay recorded HAR and verify exact recorded counter (not incremented live counter)
  const playCtx = await browser.newContext();
  const playPage = await playCtx.newPage();
  await playPage.goto('/');
  await playPage.routeFromHAR(harPath, { url: '**/api/**' });

  const replayed = await playPage.evaluate(async () => await (await fetch('/api/live')).json());
  expect(replayed).toEqual(live1);

  const replayedEcho = await playPage.evaluate(async () => {
    const r = await fetch('/api/echo', {
      method: 'POST',
      headers: { 'content-type': 'text/plain' },
      body: 'hello-har',
    });
    return await r.json();
  });
  expect(replayedEcho).toEqual({ echo: 'hello-har' });
  await playCtx.close();
});

test('context.routeFromHAR update: true records .zip and replays across pages', async ({ browser }, testInfo) => {
  const zipPath = testInfo.outputPath('recorded.zip');

  // Phase 1: record into .zip archive with attached external body files
  const recCtx = await browser.newContext();
  await recCtx.routeFromHAR(zipPath, {
    url: '**/api/**',
    update: true,
    updateMode: 'full',
    updateContent: 'attach',
  });
  const p1 = await recCtx.newPage();
  await p1.goto('/');
  const live1 = await p1.evaluate(async () => await (await fetch('/api/live')).json());
  const liveOther = await p1.evaluate(async () => await (await fetch('/api/other')).json());
  await recCtx.close();

  expect(fs.existsSync(zipPath)).toBe(true);
  const rawZip = fs.readFileSync(zipPath);
  // ZIP local file header magic bytes PK\x03\x04
  expect(rawZip[0]).toBe(0x50);
  expect(rawZip[1]).toBe(0x4b);
  expect(rawZip[2]).toBe(0x03);
  expect(rawZip[3]).toBe(0x04);

  // Phase 2: replay from .zip across a second page in a fresh context
  const playCtx = await browser.newContext();
  await playCtx.routeFromHAR(zipPath, { url: '**/api/**' });
  const p2 = await playCtx.newPage();
  await p2.goto('/');
  const replay1 = await p2.evaluate(async () => await (await fetch('/api/live')).json());
  const replayOther = await p2.evaluate(async () => await (await fetch('/api/other')).json());
  expect(replay1).toEqual(live1);
  expect(replayOther).toEqual(liveOther);
  await playCtx.close();
});
"##;

const RECORD_HAR_NEW_CONTEXT_SPEC: &str = r##"import fs from 'node:fs';
import { test, expect } from '@crewkit/playright';

test('browser.newContext recordHar writes valid .har, .zip, urlFilter, and omitContent', async ({ browser }, testInfo) => {
  // 1. Standard .har with urlFilter
  const harPath = testInfo.outputPath('ctx-recorded.har');
  const ctx1 = await browser.newContext({
    recordHar: { path: harPath, urlFilter: '**/api/**', mode: 'full', content: 'embed' },
  });
  const page1 = await ctx1.newPage();
  await page1.goto('/');
  const live1 = await page1.evaluate(async () => await (await fetch('/api/live')).json());
  await ctx1.close();

  expect(fs.existsSync(harPath)).toBe(true);
  const har1 = JSON.parse(fs.readFileSync(harPath, 'utf8'));
  expect(har1.log.version).toBe('1.2');
  const liveEntry = har1.log.entries.find((e: { request: { url: string } }) =>
    e.request.url.includes('/api/live')
  );
  expect(Boolean(liveEntry)).toBe(true);
  expect(liveEntry.response.status).toBe(200);
  expect(JSON.parse(liveEntry.response.content.text)).toEqual(live1);

  // Verify recorded HAR can be replayed via routeFromHAR
  const replayCtx = await browser.newContext();
  const replayPage = await replayCtx.newPage();
  await replayPage.goto('/');
  await replayPage.routeFromHAR(harPath, { url: '**/api/live' });
  const replayed = await replayPage.evaluate(async () => await (await fetch('/api/live')).json());
  expect(replayed).toEqual(live1);
  await replayCtx.close();

  // 2. .zip archive via recordHar
  const zipPath = testInfo.outputPath('ctx-recorded.zip');
  const ctx2 = await browser.newContext({
    recordHar: { path: zipPath, urlFilter: /\/api\/other/, mode: 'minimal' },
  });
  const page2 = await ctx2.newPage();
  await page2.goto('/');
  await page2.evaluate(async () => await (await fetch('/api/other')).json());
  await ctx2.close();

  expect(fs.existsSync(zipPath)).toBe(true);
  const replayZipCtx = await browser.newContext();
  const replayZipPage = await replayZipCtx.newPage();
  await replayZipPage.goto('/');
  await replayZipPage.routeFromHAR(zipPath, { url: '**/api/other' });
  const replayedOther = await replayZipPage.evaluate(async () => await (await fetch('/api/other')).json());
  expect(replayedOther).toEqual({ other: 'live' });
  await replayZipCtx.close();

  // 3. omitContent: true omits response body text
  const omitPath = testInfo.outputPath('ctx-omit.har');
  const ctx3 = await browser.newContext({
    recordHar: { path: omitPath, urlFilter: '**/api/live', omitContent: true },
  });
  const page3 = await ctx3.newPage();
  await page3.goto('/');
  await page3.evaluate(async () => await (await fetch('/api/live')).json());
  await ctx3.close();

  const harOmit = JSON.parse(fs.readFileSync(omitPath, 'utf8'));
  const omitEntry = harOmit.log.entries.find((e: { request: { url: string } }) =>
    e.request.url.includes('/api/live')
  );
  expect(Boolean(omitEntry)).toBe(true);
  expect(omitEntry.response.content.text).toBeUndefined();
});
"##;

const USE_RECORD_HAR_SPEC: &str = r##"import { test, expect } from '@crewkit/playright';

test('use.recordHar records traffic on worker teardown', async ({ page }) => {
  await page.goto('/');
  const res = await page.evaluate(async () => await (await fetch('/api/live')).json());
  expect(res.source).toBe('live');
});
"##;

#[test]
fn har_replay_from_json_and_not_found_and_filters() {
    let base = start_server();
    let env = RunnerEnv::new("replay", &base);
    env.write("tests/har-replay.spec.ts", HAR_REPLAY_SPEC);
    let report = env.test_json(&[]);
    assert_passed_on_all_engines(
        &report,
        &[
            "replay from .har JSON with query params, POST body, sequential replay, redirects, and header stripping",
            "notFound abort vs fallback and url filter on page and context",
        ],
    );
}

#[test]
fn har_update_round_trip_json_and_zip() {
    let base = start_server();
    let env = RunnerEnv::new("update", &base);
    env.write("tests/har-update.spec.ts", HAR_UPDATE_SPEC);
    let report = env.test_json(&[]);
    assert_passed_on_all_engines(
        &report,
        &[
            "page.routeFromHAR update: true records .har and replays offline",
            "context.routeFromHAR update: true records .zip and replays across pages",
        ],
    );
}

#[test]
fn record_har_via_new_context_and_use_option() {
    let base = start_server();

    // Part A: browser.newContext({ recordHar })
    let env = RunnerEnv::new("record-ctx", &base);
    env.write("tests/record-har.spec.ts", RECORD_HAR_NEW_CONTEXT_SPEC);
    let report = env.test_json(&[]);
    assert_passed_on_all_engines(
        &report,
        &["browser.newContext recordHar writes valid .har, .zip, urlFilter, and omitContent"],
    );

    // Part B: use.recordHar configured per project in playright.config.ts
    let use_env = RunnerEnv::new("record-use", &base);
    let projects: String = engines()
        .iter()
        .map(|e| {
            format!(
                "    {{ name: '{e}', use: {{ engine: '{e}', baseURL: '{base}', recordHar: {{ path: 'har-out/{e}.har', urlFilter: '**/api/**' }} }} }},\n"
            )
        })
        .collect();
    use_env.write(
        "playright.config.ts",
        &format!(
            "import {{ defineConfig }} from '@crewkit/playright';\n\
             export default defineConfig({{\n  testDir: './tests',\n  workers: 1,\n  projects: [\n{projects}  ],\n}});\n"
        ),
    );
    use_env.write("tests/use-record-har.spec.ts", USE_RECORD_HAR_SPEC);
    let use_report = use_env.test_json(&[]);
    assert_passed_on_all_engines(
        &use_report,
        &["use.recordHar records traffic on worker teardown"],
    );

    for &engine in engines() {
        let har_file = use_env
            .project_dir
            .join(format!("har-out/{engine}.har"));
        assert!(
            har_file.exists(),
            "expected use.recordHar output at {}",
            har_file.display()
        );
        let raw = std::fs::read_to_string(&har_file).expect("read recorded HAR");
        let parsed: Value = serde_json::from_str(&raw).expect("valid HAR JSON");
        assert_eq!(parsed["log"]["version"], "1.2");
        let entries = parsed["log"]["entries"]
            .as_array()
            .expect("HAR log.entries array");
        assert!(
            entries.iter().any(|e| {
                e["request"]["url"]
                    .as_str()
                    .is_some_and(|u| u.contains("/api/live"))
            }),
            "expected /api/live entry in {} HAR: {raw}",
            engine
        );
    }
}
