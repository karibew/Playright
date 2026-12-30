//! Real-browser end-to-end integration tests for Wave 3 (Programmatic Profile & Remote Browser APIs):
//! 1. `chromium.launchPersistentContext`: cookie + localStorage + IndexedDB persistence across
//!    close + relaunch, empty `userDataDir` temp lifecycle, `viewport: null`, `extraHTTPHeaders` +
//!    `locale`, and `webkit.launchPersistentContext` rejecting with `UnsupportedByEngine`.
//! 2. `chromium.connectOverCDP`: connecting to an externally spawned Chromium via both
//!    `http://127.0.0.1:<port>` and direct `ws://.../devtools/browser/...`, discovering pre-existing
//!    pages, evaluating + creating new contexts/pages, and verifying `browser.close()` leaves the
//!    external Chromium PID alive and pre-existing tab open.
//! 3. `chromium.launchServer` + `chromium.connect`: loopback `ws://127.0.0.1:...` with 64-hex token,
//!    concurrent multi-client isolation, sequential reconnect after one client closes, wrong token
//!    rejection without token leakage, clean `server.close()` (`'close'` + `'disconnected'`), and
//!    clean `server.kill()`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::common::RunnerEnv;

fn read_http_request(stream: &mut TcpStream) -> Option<(String, String, BTreeMap<String, String>)> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 32768 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    if buf.is_empty() {
        return None;
    }
    let req = String::from_utf8_lossy(&buf);
    let mut lines = req.split("\r\n");
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Some((method, target, headers))
}

fn spawn_wave3_http_server() -> (u16, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind wave3 test HTTP server");
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    listener.set_nonblocking(true).ok();

    thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    thread::spawn(move || {
                        let Some((_method, path, headers)) = read_http_request(&mut stream) else {
                            return;
                        };
                        let base_path = path.split('?').next().unwrap_or(&path);
                        let resp = match base_path {
                            "/existing" => {
                                let body = "<!doctype html><title>Preexisting CDP Tab</title><h1 id=\"existing\">preexisting-tab-ok</h1>";
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                )
                            }
                            "/app" => {
                                let custom_hdr = headers
                                    .get("x-wave3-hdr")
                                    .cloned()
                                    .unwrap_or_default();
                                let accept_lang = headers
                                    .get("accept-language")
                                    .cloned()
                                    .unwrap_or_default();
                                let body = format!(
                                    "<!doctype html><title>Wave3 App</title>\
                                     <div id=\"hdr\">{custom_hdr}</div>\
                                     <div id=\"lang\">{accept_lang}</div>"
                                );
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                )
                            }
                            _ => {
                                let body = "not-found";
                                format!(
                                    "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                )
                            }
                        };
                        let _ = stream.write_all(resp.as_bytes());
                    });
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    (port, stop)
}

fn http_json_loopback(method: &str, port: u16, path: &str) -> Option<Value> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut split_opt: Option<usize> = None;
    let mut content_len: Option<usize> = None;
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if split_opt.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        split_opt = Some(pos);
                        let head = String::from_utf8_lossy(&raw[..pos]);
                        for line in head.lines().skip(1) {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse::<usize>().ok();
                                }
                            }
                        }
                    }
                }
                if let (Some(pos), Some(cl)) = (split_opt, content_len) {
                    if raw.len() >= pos + 4 + cl {
                        break;
                    }
                }
            }
            Err(_) => break,
        }
    }
    let split = split_opt?;
    let body = match content_len {
        Some(cl) if raw.len() >= split + 4 + cl => &raw[split + 4..split + 4 + cl],
        _ => &raw[split + 4..],
    };
    serde_json::from_slice(body).ok()
}

fn http_get_json_loopback(port: u16, path: &str) -> Option<Value> {
    http_json_loopback("GET", port, path)
}

struct ExternalChromeGuard {
    child: Child,
    profile_dir: PathBuf,
    cdp_port: u16,
    ws_url: String,
}

impl ExternalChromeGuard {
    fn spawn(runtime_dir: &std::path::Path, initial_url: &str) -> Self {
        let bin = playright_cdp::discover_chrome_binary_for_mode(runtime_dir, "auto", true)
            .expect("discover Chromium binary for external CDP test");
        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let profile_dir = std::env::temp_dir().join(format!(
            "pr-ext-cdp-{}-{uniq:x}",
            std::process::id()
        ));
        fs::create_dir_all(&profile_dir).expect("create external Chrome profile dir");

        let mut cmd = Command::new(&bin);
        cmd.arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile_dir.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-sync")
            .arg("--disable-gpu")
            .arg("--enable-unsafe-swiftshader")
            .arg("--password-store=basic")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(target_os = "macos")]
        cmd.arg("--use-mock-keychain");
        #[cfg(target_os = "linux")]
        {
            cmd.arg("--disable-dev-shm-usage");
            if std::env::var_os("CI").is_some() || unsafe { libc::geteuid() == 0 } {
                cmd.arg("--no-sandbox");
            }
        }
        if !playright_cdp::launcher::is_headless_shell_binary(&bin) {
            cmd.arg("--headless=new");
        }
        cmd.arg(initial_url);

        let child = cmd.spawn().expect("spawn external Chromium");
        let mut guard = Self {
            child,
            profile_dir,
            cdp_port: 0,
            ws_url: String::new(),
        };

        let port_file = guard.profile_dir.join("DevToolsActivePort");
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if let Ok(Some(status)) = guard.child.try_wait() {
                panic!("external Chromium exited early with status {status}");
            }
            if let Ok(content) = fs::read_to_string(&port_file) {
                let mut lines = content.lines();
                if let (Some(port_line), Some(path_line)) = (lines.next(), lines.next()) {
                    if let Ok(port) = port_line.trim().parse::<u16>() {
                        if port > 0 && path_line.trim().starts_with('/') {
                            guard.cdp_port = port;
                            guard.ws_url =
                                format!("ws://127.0.0.1:{port}{}", path_line.trim());
                            break;
                        }
                    }
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(
            guard.cdp_port > 0,
            "timed out waiting for external Chromium DevToolsActivePort"
        );

        // Wait until /json/list responds; chrome-headless-shell ignores positional URL args, so
        // open the initial page explicitly via `PUT /json/new?<url>` if not already present.
        let ready_deadline = Instant::now() + Duration::from_secs(10);
        let mut tab_ready = false;
        let mut opened_via_api = false;
        while Instant::now() < ready_deadline {
            if let Some(list) = http_get_json_loopback(guard.cdp_port, "/json/list") {
                if list.as_array().is_some_and(|arr| {
                    arr.iter().any(|t| {
                        t["type"].as_str() == Some("page")
                            && t["url"].as_str().is_some_and(|u| u.contains("/existing"))
                    })
                }) {
                    tab_ready = true;
                    break;
                }
                if !opened_via_api {
                    opened_via_api = true;
                    let _ = http_json_loopback(
                        "PUT",
                        guard.cdp_port,
                        &format!("/json/new?{initial_url}"),
                    );
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(
            tab_ready,
            "external Chromium did not open initial page {initial_url} in /json/list"
        );
        guard
    }
}

impl Drop for ExternalChromeGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.profile_dir);
    }
}

#[test]
fn wave3_persistent_context_connect_over_cdp_and_launch_server_e2e() {
    let (http_port, stop_http) = spawn_wave3_http_server();
    let origin = format!("http://127.0.0.1:{http_port}");
    let existing_url = format!("{origin}/existing");

    let env = RunnerEnv::with_shared_config(
        "pr-w3-remote",
        "wave3-remote",
        "import { defineConfig } from '@crewkit/playright';\n\
         export default defineConfig({ testDir: './tests', fullyParallel: false, workers: 1, timeout: 60000 });\n",
    );

    let mut ext_chrome = ExternalChromeGuard::spawn(&env.runtime_dir, &existing_url);
    let cdp_http_url = format!("http://127.0.0.1:{}", ext_chrome.cdp_port);
    let cdp_ws_url = ext_chrome.ws_url.clone();

    let spec = format!(
        r#"
import {{ test, expect }} from '@playwright/test';
import {{ chromium, webkit }} from '@crewkit/playright';
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';

const ORIGIN = {origin:?};
const CDP_HTTP_URL = {cdp_http_url:?};
const CDP_WS_URL = {cdp_ws_url:?};

test('1. launchPersistentContext persists cookies, localStorage, IndexedDB, supports viewport:null and headers/locale', async () => {{
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-w3-persist-'));
  try {{
    // Session 1: write cookie + localStorage + IndexedDB
    const ctx1 = await chromium.launchPersistentContext(profileDir, {{
      viewport: null,
      extraHTTPHeaders: {{ 'x-wave3-hdr': 'persist-hdr-ok' }},
      locale: 'fr-FR',
    }});
    try {{
      expect(ctx1.pages().length).toBe(1);
      const page1 = ctx1.pages()[0];
      expect(page1.viewportSize()).toBeNull();

      await page1.goto(`${{ORIGIN}}/app`);
      await expect(page1.locator('#hdr')).toHaveText('persist-hdr-ok');
      const navLang = await page1.evaluate(() => navigator.language);
      expect(navLang.toLowerCase()).toContain('fr');

      await ctx1.addCookies([{{
        name: 'w3_cookie',
        value: 'persisted_cookie_val',
        url: ORIGIN,
        expires: Math.floor(Date.now() / 1000) + 3600,
      }}]);
      await page1.evaluate(async () => {{
        localStorage.setItem('w3_ls', 'persisted_ls_val');
        await new Promise<void>((resolve, reject) => {{
          const req = indexedDB.open('w3_db', 1);
          req.onupgradeneeded = () => {{
            req.result.createObjectStore('kv');
          }};
          req.onsuccess = () => {{
            const db = req.result;
            const tx = db.transaction('kv', 'readwrite');
            tx.objectStore('kv').put('persisted_idb_val', 'k1');
            tx.oncomplete = () => {{
              db.close();
              resolve();
            }};
            tx.onerror = () => reject(tx.error);
          }};
          req.onerror = () => reject(req.error);
        }});
      }});
    }} finally {{
      await ctx1.close();
    }}

    // Session 2: relaunch with same userDataDir and verify persistence
    const ctx2 = await chromium.launchPersistentContext(profileDir);
    try {{
      expect(ctx2.pages().length).toBe(1);
      const page2 = ctx2.pages()[0];
      await page2.goto(`${{ORIGIN}}/app`);

      const cookies = await ctx2.cookies([ORIGIN]);
      expect(cookies.find((c) => c.name === 'w3_cookie')?.value).toBe('persisted_cookie_val');

      const stored = await page2.evaluate(async () => {{
        const ls = localStorage.getItem('w3_ls');
        const idb = await new Promise<unknown>((resolve, reject) => {{
          const req = indexedDB.open('w3_db', 1);
          req.onsuccess = () => {{
            const db = req.result;
            const tx = db.transaction('kv', 'readonly');
            const get = tx.objectStore('kv').get('k1');
            get.onsuccess = () => {{
              db.close();
              resolve(get.result);
            }};
            get.onerror = () => reject(get.error);
          }};
          req.onerror = () => reject(req.error);
        }});
        return {{ ls, idb }};
      }});
      expect(stored.ls).toBe('persisted_ls_val');
      expect(stored.idb).toBe('persisted_idb_val');
    }} finally {{
      await ctx2.close();
    }}

    // Empty userDataDir ('') creates & cleans up ephemeral dir cleanly
    const ephemeral = await chromium.launchPersistentContext('');
    try {{
      expect(ephemeral.pages().length).toBe(1);
      await ephemeral.pages()[0].goto(`${{ORIGIN}}/app`);
      expect(await ephemeral.pages()[0].title()).toBe('Wave3 App');
    }} finally {{
      await ephemeral.close();
    }}

    // webkit.launchPersistentContext rejects with UnsupportedByEngine
    let wkErr: unknown = null;
    try {{
      await webkit.launchPersistentContext(profileDir);
    }} catch (e) {{
      wkErr = e;
    }}
    expect(wkErr).toBeTruthy();
    const wkCode = (wkErr as {{ code?: string }})?.code ?? '';
    expect(wkCode === 'UNSUPPORTED_BY_ENGINE' || /unsupported|webkit/i.test(String(wkErr))).toBe(true);
  }} finally {{
    fs.rmSync(profileDir, {{ recursive: true, force: true }});
  }}
}});

test('2. connectOverCDP connects via HTTP and WS, inspects existing page, creates newContext, and detaches cleanly', async () => {{
  // Connect via http://127.0.0.1:<port>
  const bHttp = await chromium.connectOverCDP(CDP_HTTP_URL);
  try {{
    expect(bHttp.contexts().length).toBeGreaterThanOrEqual(1);
    const defaultPages = bHttp.contexts()[0].pages();
    const existing = defaultPages.find((p) => p.url().includes('/existing'));
    expect(existing).toBeTruthy();
    expect(await existing!.evaluate(() => document.getElementById('existing')?.textContent)).toBe('preexisting-tab-ok');

    // Can also create a fresh isolated context & page on the external browser
    const extraCtx = await bHttp.newContext();
    try {{
      const p = await extraCtx.newPage();
      await p.goto(`${{ORIGIN}}/app`);
      expect(await p.title()).toBe('Wave3 App');
    }} finally {{
      await extraCtx.close();
    }}
  }} finally {{
    await bHttp.close();
  }}

  // Reconnect directly via ws://.../devtools/browser/...
  const bWs = await chromium.connectOverCDP(CDP_WS_URL);
  try {{
    const existing = bWs.contexts()[0].pages().find((p) => p.url().includes('/existing'));
    expect(existing).toBeTruthy();
    expect(await existing!.title()).toBe('Preexisting CDP Tab');
  }} finally {{
    await bWs.close();
  }}
}});

test('3. launchServer + connect supports concurrent isolated clients, reconnect, token validation, close, and kill', async () => {{
  const server = await chromium.launchServer();
  let serverClosed = false;
  server.on('close', () => {{
    serverClosed = true;
  }});

  const endpoint = server.wsEndpoint();
  expect(endpoint).toMatch(/^ws:\/\/127\.0\.0\.1:\d+\/[0-9a-f]{{64}}$/);
  const proc = server.process();
  expect(proc).toBeTruthy();
  expect(proc!.pid).toBeGreaterThan(0);

  const b1 = await chromium.connect(endpoint);
  const b2 = await chromium.connect(endpoint);
  let b2Disconnected = false;
  b2.on('disconnected', () => {{
    b2Disconnected = true;
  }});

  // Concurrent isolated contexts between b1 and b2
  const c1 = await b1.newContext();
  const p1 = await c1.newPage();
  await p1.goto(`${{ORIGIN}}/app`);
  await c1.addCookies([{{ name: 'who', value: 'client1', url: ORIGIN }}]);
  await p1.evaluate(() => localStorage.setItem('owner', 'b1'));

  const c2 = await b2.newContext();
  const p2 = await c2.newPage();
  await p2.goto(`${{ORIGIN}}/app`);
  expect((await c2.cookies([ORIGIN])).find((c) => c.name === 'who')).toBeUndefined();
  expect(await p2.evaluate(() => localStorage.getItem('owner'))).toBeNull();

  // Closing b1 must NOT affect b2 and must allow b3 to connect
  await b1.close();
  expect(await p2.evaluate(() => document.title)).toBe('Wave3 App');

  const b3 = await chromium.connect(endpoint);
  try {{
    const p3 = await b3.newPage();
    await p3.goto(`${{ORIGIN}}/app`);
    expect(await p3.title()).toBe('Wave3 App');
  }} finally {{
    await b3.close();
  }}

  // Wrong token rejects cleanly without leaking the bad token
  const badToken = 'f'.repeat(64);
  const badEndpoint = endpoint.replace(/\/[0-9a-f]{{64}}$/, `/${{badToken}}`);
  let authErr: unknown = null;
  try {{
    await chromium.connect(badEndpoint, {{ timeout: 3000 }});
  }} catch (e) {{
    authErr = e;
  }}
  expect(authErr).toBeTruthy();
  expect(String(authErr)).not.toContain(badToken);

  // server.close() emits 'close' on server and 'disconnected' on b2
  await server.close();
  expect(serverClosed).toBe(true);
  await expect.poll(() => b2Disconnected, {{ timeout: 5000 }}).toBe(true);

  // server.kill() also cleans up cleanly and emits 'close'
  const server2 = await chromium.launchServer();
  let server2Closed = false;
  server2.on('close', () => {{
    server2Closed = true;
  }});
  await server2.kill();
  expect(server2Closed).toBe(true);
}});
"#
    );

    env.write("tests/wave3_remote.spec.ts", &spec);
    let report = env.test_json(&["tests/wave3_remote.spec.ts", "--browser", "chromium"]);
    assert_eq!(
        report["stats"]["failed"].as_u64(),
        Some(0),
        "Wave 3 integration suite failed: {report:#}"
    );
    assert_eq!(
        report["stats"]["passed"].as_u64(),
        Some(3),
        "expected all 3 Wave 3 tests to pass: {report:#}"
    );

    // Verify external Chromium is STILL alive and pre-existing tab is STILL open after connectOverCDP browser.close()!
    assert!(
        matches!(ext_chrome.child.try_wait(), Ok(None)),
        "external Chromium process must remain alive after connectOverCDP browser.close()"
    );
    let list_after = http_get_json_loopback(ext_chrome.cdp_port, "/json/list")
        .expect("/json/list must still respond after connectOverCDP browser.close()");
    assert!(
        list_after.as_array().is_some_and(|arr| {
            arr.iter().any(|t| {
                t["type"].as_str() == Some("page")
                    && t["url"].as_str().is_some_and(|u| u.contains("/existing"))
            })
        }),
        "pre-existing external Chromium tab must remain open after browser.close(): {list_after:#}"
    );

    drop(ext_chrome);
    stop_http.store(true, Ordering::Relaxed);
}
