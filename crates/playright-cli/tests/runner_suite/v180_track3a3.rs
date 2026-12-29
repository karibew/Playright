//! Real-browser acceptance tests for PlayRight v1.8.0 Track 3A-3:
//! (a) Local HTTP proxy server requiring `407 Proxy Authentication Required` + origin server
//!     returning `401 Unauthorized`: proxy credentials answer `407` and NEVER appear in origin
//!     `401` requests; `httpCredentials` answer origin `401` and NEVER appear in `407` proxy
//!     requests.
//! (b) `context.setHTTPCredentials(null)` revokes credentials on already-open pages + newly
//!     opened popups (next request gets `401`, even when `send: 'always'` was used), preserves
//!     unrelated `extraHTTPHeaders`, and keeps proxy `407` auth working when proxy auth is set.
//! (c) `acceptDownloads: false` cancels downloads on BOTH Chromium and WebKit (macOS), including
//!     child pages.
//! (d) `permissions: ['clipboard-read']` granted at context lease time on Chromium & WebKit;
//!     invalid `proxy.server` (CRLF) rejected; WebKit `proxy` returns `UnsupportedByEngine`.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use base64::Engine as _;

use crate::common::{engines, RunnerEnv};

#[derive(Default)]
struct TrafficAudit {
    proxy_auth_headers: Vec<String>,
    origin_auth_headers: Vec<String>,
    origin_proxy_auth_headers: Vec<String>,
    proxy_hits: usize,
}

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

fn spawn_origin_server(audit: Arc<Mutex<TrafficAudit>>) -> (u16, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind origin server");
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    listener.set_nonblocking(true).ok();

    let expected_origin_auth = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("originuser:originpass")
    );

    thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let audit_c = Arc::clone(&audit);
                    let expected = expected_origin_auth.clone();
                    thread::spawn(move || {
                        let Some((_method, path, headers)) = read_http_request(&mut stream) else {
                            return;
                        };
                        {
                            let mut log = audit_c.lock().unwrap();
                            if let Some(auth) = headers.get("authorization") {
                                log.origin_auth_headers.push(auth.clone());
                            }
                            if let Some(pauth) = headers.get("proxy-authorization") {
                                log.origin_proxy_auth_headers.push(pauth.clone());
                            }
                        }

                        let x_keep = headers.get("x-keep").cloned().unwrap_or_default();
                        let base_path = path.split('?').next().unwrap_or(&path);
                        let resp = match base_path {
                            "/origin-401" => {
                                if headers.get("authorization").map(String::as_str)
                                    == Some(expected.as_str())
                                {
                                    let body = format!("origin-authed|keep={x_keep}");
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                        body.len()
                                    )
                                } else {
                                    let body = format!("origin-denied|keep={x_keep}");
                                    format!(
                                        "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"TestOrigin\"\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                        body.len()
                                    )
                                }
                            }
                            "/open" => {
                                let body = format!(
                                    "<!doctype html><title>Open</title><div id=\"status\">open-ok|keep={x_keep}</div>"
                                );
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                )
                            }
                            "/popup-host" => {
                                let body = r#"<!doctype html><title>Popup Host</title>
<button id="open-pop" onclick="window.open('/open', 'pop')">Open Popup</button>"#;
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                )
                            }
                            "/download-page" => {
                                let body = r#"<!doctype html><title>Downloads</title>
<a id="dl-link" href="/file.txt" download="hello.txt">Download File</a>"#;
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                )
                            }
                            "/file.txt" => {
                                let body = "hello-download-payload";
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"hello.txt\"\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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

fn spawn_auth_proxy_server(
    origin_port: u16,
    audit: Arc<Mutex<TrafficAudit>>,
) -> (u16, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind auth proxy");
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    listener.set_nonblocking(true).ok();

    let expected_proxy_auth = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("proxyuser:proxypass")
    );

    thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut client, _)) => {
                    let _ = client.set_nonblocking(false);
                    let audit_c = Arc::clone(&audit);
                    let expected = expected_proxy_auth.clone();
                    thread::spawn(move || {
                        let Some((method, target, headers)) = read_http_request(&mut client) else {
                            return;
                        };
                        {
                            let mut log = audit_c.lock().unwrap();
                            log.proxy_hits += 1;
                            if let Some(pauth) = headers.get("proxy-authorization") {
                                log.proxy_auth_headers.push(pauth.clone());
                            }
                        }

                        if headers.get("proxy-authorization").map(String::as_str)
                            != Some(expected.as_str())
                        {
                            let body = "proxy auth required";
                            let resp = format!(
                                "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"TestProxy\"\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = client.write_all(resp.as_bytes());
                            return;
                        }

                        // Extract path from absolute proxy URL `http://origin.test:<port>/path`
                        let path = if let Some(rest) = target.strip_prefix("http://") {
                            match rest.find('/') {
                                Some(idx) => &rest[idx..],
                                None => "/",
                            }
                        } else if target.starts_with('/') {
                            target.as_str()
                        } else {
                            "/"
                        };

                        let Ok(mut upstream) = TcpStream::connect(("127.0.0.1", origin_port))
                        else {
                            let _ = client.write_all(
                                b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 11\r\nConnection: close\r\n\r\nbad gateway",
                            );
                            return;
                        };
                        let _ = upstream.set_read_timeout(Some(Duration::from_secs(3)));
                        let mut fwd = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{origin_port}\r\nConnection: close\r\n");
                        for (k, v) in &headers {
                            if k == "host"
                                || k == "connection"
                                || k == "proxy-connection"
                                || k == "proxy-authorization"
                            {
                                continue;
                            }
                            fwd.push_str(&format!("{k}: {v}\r\n"));
                        }
                        fwd.push_str("\r\n");
                        if upstream.write_all(fwd.as_bytes()).is_err() {
                            return;
                        }
                        let mut resp_bytes = Vec::new();
                        let _ = upstream.read_to_end(&mut resp_bytes);
                        let _ = client.write_all(&resp_bytes);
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

#[test]
fn v180_track3a3_proxy_auth_isolation_http_creds_downloads_and_permissions() {
    let audit = Arc::new(Mutex::new(TrafficAudit::default()));
    let (origin_port, stop_origin) = spawn_origin_server(Arc::clone(&audit));
    let (proxy_port, stop_proxy) = spawn_auth_proxy_server(origin_port, Arc::clone(&audit));

    let env = RunnerEnv::with_shared_config(
        "pr-t3a3",
        "context-auth-proxy",
        "import { defineConfig } from '@crewkit/playright';\nexport default defineConfig({ testDir: './tests', fullyParallel: true, workers: 2 });\n",
    );
    let active = engines();

    let origin_direct = format!("http://127.0.0.1:{origin_port}");
    let origin_proxied = format!("http://origin.test:{origin_port}");
    let proxy_server = format!("http://127.0.0.1:{proxy_port}");
    let proxy_basic = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("proxyuser:proxypass")
    );
    let origin_basic = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("originuser:originpass")
    );

    let spec = format!(
        r#"
import {{ test, expect }} from '@playwright/test';

const ORIGIN_DIRECT = {origin_direct:?};
const ORIGIN_PROXIED = {origin_proxied:?};
const PROXY_SERVER = {proxy_server:?};

test('(a) proxy 407 and origin 401 credentials are strictly isolated on Chromium', async ({{ browser }}) => {{
  // 1. Both proxy creds AND httpCredentials: answers 407 with proxy creds and 401 with origin creds.
  const ctxBoth = await browser.newContext({{
    proxy: {{ server: PROXY_SERVER, username: 'proxyuser', password: 'proxypass' }},
    httpCredentials: {{ username: 'originuser', password: 'originpass' }},
  }});
  try {{
    const page = await ctxBoth.newPage();
    const res = await page.goto(`${{ORIGIN_PROXIED}}/origin-401`);
    expect(res?.status()).toBe(200);
    await expect(page.locator('body')).toContainText('origin-authed');
  }} finally {{
    await ctxBoth.close();
  }}

  // 2. Proxy creds ONLY (no httpCredentials): passes 407, MUST get 401 from origin (proxy creds NEVER sent to origin).
  const ctxProxyOnly = await browser.newContext({{
    proxy: {{ server: PROXY_SERVER, username: 'proxyuser', password: 'proxypass' }},
  }});
  try {{
    const page = await ctxProxyOnly.newPage();
    const res = await page.goto(`${{ORIGIN_PROXIED}}/origin-401`);
    expect(res?.status()).toBe(401);
    await expect(page.locator('body')).toContainText('origin-denied');
  }} finally {{
    await ctxProxyOnly.close();
  }}

  // 3. Proxy WITHOUT proxy creds + httpCredentials: MUST NOT send httpCredentials to 407 proxy challenge.
  const ctxOriginOnly = await browser.newContext({{
    proxy: {{ server: PROXY_SERVER }},
    httpCredentials: {{ username: 'originuser', password: 'originpass' }},
  }});
  try {{
    const page = await ctxOriginOnly.newPage();
    let failedOr407 = false;
    try {{
      const res = await page.goto(`${{ORIGIN_PROXIED}}/open`, {{ timeout: 5000 }});
      if (!res || res.status() === 407) failedOr407 = true;
    }} catch {{
      failedOr407 = true;
    }}
    expect(failedOr407).toBe(true);
  }} finally {{
    await ctxOriginOnly.close();
  }}

  // 4. Direct context after proxied contexts still connects directly (prewarmed pool not polluted).
  const ctxDirect = await browser.newContext();
  try {{
    const page = await ctxDirect.newPage();
    const res = await page.goto(`${{ORIGIN_DIRECT}}/open`);
    expect(res?.status()).toBe(200);
    await expect(page.locator('#status')).toContainText('open-ok');
  }} finally {{
    await ctxDirect.close();
  }}
}});

test('(b) setHTTPCredentials(null) revokes credentials on live pages, popups, and keeps proxy auth active', async ({{ browser }}) => {{
  const ctx = await browser.newContext({{
    extraHTTPHeaders: {{ 'X-Keep': 'yes' }},
    httpCredentials: {{ username: 'originuser', password: 'originpass', send: 'always' }},
  }});
  try {{
    const page = await ctx.newPage();
    await page.goto(`${{ORIGIN_DIRECT}}/popup-host`);

    const before = await page.evaluate(async (u) => {{
      const r = await fetch(`${{u}}/origin-401`, {{ cache: 'no-store' }});
      return {{ status: r.status, text: await r.text() }};
    }}, ORIGIN_DIRECT);
    expect(before.status).toBe(200);
    expect(before.text).toBe('origin-authed|keep=yes');

    // Revoke credentials: already-open page AND newly opened popup MUST receive 401 while keeping X-Keep.
    await ctx.setHTTPCredentials(null);

    const afterRevoke = await page.evaluate(async (u) => {{
      const r = await fetch(`${{u}}/origin-401`, {{ cache: 'no-store' }});
      return {{ status: r.status, text: await r.text() }};
    }}, ORIGIN_DIRECT);
    expect(afterRevoke.status).toBe(401);
    expect(afterRevoke.text).toBe('origin-denied|keep=yes');

    const [popup] = await Promise.all([
      page.waitForEvent('popup'),
      page.click('#open-pop'),
    ]);
    await popup.waitForLoadState('domcontentloaded');
    const popupAfterRevoke = await popup.evaluate(async (u) => {{
      const r = await fetch(`${{u}}/origin-401`, {{ cache: 'no-store' }});
      return {{ status: r.status, text: await r.text() }};
    }}, ORIGIN_DIRECT);
    expect(popupAfterRevoke.status).toBe(401);
    expect(popupAfterRevoke.text).toBe('origin-denied|keep=yes');

    // Re-grant credentials dynamically: both live page and popup authenticate again.
    await ctx.setHTTPCredentials({{ username: 'originuser', password: 'originpass', send: 'always' }});
    const regranted = await popup.evaluate(async (u) => {{
      const r = await fetch(`${{u}}/origin-401`, {{ cache: 'no-store' }});
      return {{ status: r.status, text: await r.text() }};
    }}, ORIGIN_DIRECT);
    expect(regranted.status).toBe(200);
    expect(regranted.text).toBe('origin-authed|keep=yes');
  }} finally {{
    await ctx.close();
  }}

  // Combined proxy auth + httpCredentials -> setHTTPCredentials(null) MUST keep 407 proxy auth active!
  const ctxProxyAndHttp = await browser.newContext({{
    proxy: {{ server: PROXY_SERVER, username: 'proxyuser', password: 'proxypass' }},
    httpCredentials: {{ username: 'originuser', password: 'originpass', send: 'always' }},
  }});
  try {{
    const page = await ctxProxyAndHttp.newPage();
    const r1 = await page.goto(`${{ORIGIN_PROXIED}}/origin-401`);
    expect(r1?.status()).toBe(200);

    await ctxProxyAndHttp.setHTTPCredentials(null);
    const r2 = await page.goto(`${{ORIGIN_PROXIED}}/origin-401`);
    expect(r2?.status()).toBe(401);
    await expect(page.locator('body')).toContainText('origin-denied');
  }} finally {{
    await ctxProxyAndHttp.close();
  }}

  // Default `send: 'unauthorized'` mode (401 challenge via Fetch.authRequired):
  // `setHTTPCredentials(null)` MUST genuinely revoke credentials cached in Chromium's HttpAuthCache
  // on both the live page and a newly opened popup, WITHOUT wiping unrelated context cookies!
  const ctxChallenge = await browser.newContext();
  try {{
    await ctxChallenge.addCookies([
      {{ name: 'sid', value: 'keep-me', url: ORIGIN_DIRECT, httpOnly: true }},
    ]);
    await ctxChallenge.setHTTPCredentials({{ username: 'originuser', password: 'originpass' }});
    const page = await ctxChallenge.newPage();
    const granted = await page.goto(`${{ORIGIN_DIRECT}}/origin-401`);
    expect(granted?.status()).toBe(200);
    await expect(page.locator('body')).toContainText('origin-authed');

    // Revoke credentials: same origin/path MUST now return 401 on live page AND popup!
    await ctxChallenge.setHTTPCredentials(null);
    const revoked = await page.goto(`${{ORIGIN_DIRECT}}/origin-401`);
    expect(revoked?.status()).toBe(401);
    await expect(page.locator('body')).toContainText('origin-denied');

    await page.goto(`${{ORIGIN_DIRECT}}/popup-host`);
    const [popup] = await Promise.all([
      page.waitForEvent('popup'),
      page.click('#open-pop'),
    ]);
    await popup.waitForLoadState('domcontentloaded');
    const popRevoked = await popup.goto(`${{ORIGIN_DIRECT}}/origin-401`);
    expect(popRevoked?.status()).toBe(401);
    await expect(popup.locator('body')).toContainText('origin-denied');

    // Existing HttpOnly session cookie MUST survive auth revocation intact!
    const cookies = await ctxChallenge.cookies([ORIGIN_DIRECT]);
    const sid = cookies.find((c) => c.name === 'sid');
    expect(sid?.value).toBe('keep-me');
    expect(sid?.httpOnly).toBe(true);
  }} finally {{
    await ctxChallenge.close();
  }}
}});

test('(c) acceptDownloads: false cancels downloads on Chromium', async ({{ browser }}) => {{
  const ctxAllow = await browser.newContext({{ acceptDownloads: true }});
  try {{
    const page = await ctxAllow.newPage();
    await page.goto(`${{ORIGIN_DIRECT}}/download-page`);
    const [dl] = await Promise.all([
      page.waitForEvent('download'),
      page.click('#dl-link'),
    ]);
    expect(dl.suggestedFilename()).toBe('hello.txt');
    const p = await dl.path();
    expect(p).toBeTruthy();
  }} finally {{
    await ctxAllow.close();
  }}

  const ctxDeny = await browser.newContext({{ acceptDownloads: false }});
  try {{
    const page = await ctxDeny.newPage();
    await page.goto(`${{ORIGIN_DIRECT}}/download-page`);
    const dlWait = page.waitForEvent('download', {{ timeout: 350 }});
    await page.click('#dl-link');
    let timedOut = false;
    try {{
      await dlWait;
    }} catch {{
      timedOut = true;
    }}
    expect(timedOut).toBe(true);

    // Child page in same context also denies downloads.
    const child = await ctxDeny.newPage();
    await child.goto(`${{ORIGIN_DIRECT}}/download-page`);
    const childDlWait = child.waitForEvent('download', {{ timeout: 350 }});
    await child.click('#dl-link');
    let childTimedOut = false;
    try {{
      await childDlWait;
    }} catch {{
      childTimedOut = true;
    }}
    expect(childTimedOut).toBe(true);
  }} finally {{
    await ctxDeny.close();
  }}
}});

test('(d) permissions at context lease and invalid proxy.server rejection on Chromium', async ({{ browser }}) => {{
  const ctxPerm = await browser.newContext({{
    permissions: ['clipboard-read'],
  }});
  try {{
    const page = await ctxPerm.newPage();
    await page.goto(`${{ORIGIN_DIRECT}}/open`);
    const state = await page.evaluate(async () => {{
      const s = await navigator.permissions.query({{ name: 'clipboard-read' as PermissionName }});
      return s.state;
    }});
    expect(state).toBe('granted');
  }} finally {{
    await ctxPerm.close();
  }}

  // Invalid proxy.server (CRLF injection) MUST be rejected before context creation.
  let crlfErr = '';
  try {{
    await browser.newContext({{
      proxy: {{ server: 'http://127.0.0.1:8080\r\nX-Injected: 1' }},
    }});
  }} catch (e) {{
    crlfErr = String(e);
  }}
  expect(crlfErr).toMatch(/proxy\.server/i);
}});
"#
    );

    if active.contains(&"chromium") {
        env.write("tests/t3a3_chromium.spec.ts", &spec);
        // Run Chromium tests with --workers=1 so concurrent browser.newContext() calls do not
        // toggle Chromium's global CDP Browser.setDownloadBehavior(eventsEnabled) during test (c).
        let report = env.test_json(&[
            "tests/t3a3_chromium.spec.ts",
            "--browser",
            "chromium",
            "--workers=1",
        ]);
        assert_eq!(
            report["stats"]["failed"].as_u64(),
            Some(0),
            "Chromium Track 3A-3 suite failed: {report:#}"
        );
        assert_eq!(
            report["stats"]["passed"].as_u64(),
            Some(4),
            "expected 4 Chromium Track 3A-3 tests to pass: {report:#}"
        );

        // Verify wire-level audit log: ZERO cross-leakage between proxy and origin credentials!
        let log = audit.lock().unwrap();
        assert!(log.proxy_hits >= 3, "expected proxy hits >= 3, got {}", log.proxy_hits);
        assert!(
            log.proxy_auth_headers.iter().any(|h| h == &proxy_basic),
            "expected proxy_basic in proxy_auth_headers: {:?}",
            log.proxy_auth_headers
        );
        assert!(
            !log.proxy_auth_headers.iter().any(|h| h == &origin_basic),
            "SECURITY VIOLATION: origin httpCredentials leaked to proxy 407: {:?}",
            log.proxy_auth_headers
        );
        assert!(
            log.origin_auth_headers.iter().any(|h| h == &origin_basic),
            "expected origin_basic in origin_auth_headers: {:?}",
            log.origin_auth_headers
        );
        assert!(
            !log.origin_auth_headers.iter().any(|h| h == &proxy_basic),
            "SECURITY VIOLATION: proxy credentials leaked to origin 401: {:?}",
            log.origin_auth_headers
        );
        assert!(
            log.origin_proxy_auth_headers.is_empty(),
            "origin should never receive Proxy-Authorization: {:?}",
            log.origin_proxy_auth_headers
        );
    }

    // macOS WebKit parity checks: acceptDownloads: false, permissions at lease time,
    // setHTTPCredentials(null), and explicit UnsupportedByEngine for per-context proxy.
    #[cfg(target_os = "macos")]
    if active.contains(&"webkit") {
        let origin_wk_proxy = format!("http://playright-test.localhost:{origin_port}");
        let wk_spec = format!(
            r#"
import {{ test, expect }} from '@playwright/test';

const ORIGIN_DIRECT = {origin_direct:?};
const ORIGIN_WK_PROXY = {origin_wk_proxy:?};
const PROXY_SERVER = {proxy_server:?};

test('WebKit: acceptDownloads: false cancels downloads', async ({{ browser }}) => {{
  const ctxDeny = await browser.newContext({{ engine: 'webkit', acceptDownloads: false }});
  try {{
    const page = await ctxDeny.newPage();
    await page.goto(`${{ORIGIN_DIRECT}}/download-page`);
    const dlWait = page.waitForEvent('download', {{ timeout: 350 }});
    await page.click('#dl-link');
    let timedOut = false;
    try {{
      await dlWait;
    }} catch {{
      timedOut = true;
    }}
    expect(timedOut).toBe(true);
  }} finally {{
    await ctxDeny.close();
  }}
}});

test('WebKit: setHTTPCredentials(null) revokes credentials on live context', async ({{ browser }}) => {{
  let ctx;
  try {{
    ctx = await browser.newContext({{
      engine: 'webkit',
      httpCredentials: {{ username: 'originuser', password: 'originpass', send: 'always' }},
    }});
  }} catch (err) {{
    if (/requires macOS 14\+/i.test(String(err))) return;
    throw err;
  }}
  try {{
    const page = await ctx.newPage();
    const r1 = await page.goto(`${{ORIGIN_WK_PROXY}}/origin-401`);
    expect(r1?.status()).toBe(200);
    await expect(page.locator('body')).toContainText('origin-authed');

    await ctx.setHTTPCredentials(null);
    const r2 = await page.goto(`${{ORIGIN_WK_PROXY}}/origin-401`);
    expect(r2?.status()).toBe(401);
    await expect(page.locator('body')).toContainText('origin-denied');

    // Default omitted `send` (`unauthorized` 401 challenge-response) -> 200 -> revoke -> 401.
    await ctx.setHTTPCredentials({{ username: 'originuser', password: 'originpass' }});
    const r3 = await page.goto(`${{ORIGIN_WK_PROXY}}/origin-401`);
    expect(r3?.status()).toBe(200);
    await expect(page.locator('body')).toContainText('origin-authed');

    await ctx.setHTTPCredentials(null);
    const r4 = await page.goto(`${{ORIGIN_WK_PROXY}}/origin-401`);
    expect(r4?.status()).toBe(401);
    await expect(page.locator('body')).toContainText('origin-denied');
  }} finally {{
    await ctx.close();
  }}
}});

test('WebKit: permissions at context lease and per-context proxy returns UnsupportedByEngine', async ({{ browser }}) => {{
  const ctxPerm = await browser.newContext({{
    engine: 'webkit',
    permissions: ['clipboard-read'],
  }});
  try {{
    const page = await ctxPerm.newPage();
    await page.goto(`${{ORIGIN_DIRECT}}/open`);
    const state = await page.evaluate(async () => {{
      const s = await navigator.permissions.query({{ name: 'clipboard-read' as PermissionName }});
      return s.state;
    }});
    expect(state).toBe('granted');
  }} finally {{
    await ctxPerm.close();
  }}

  let proxyErr: unknown = null;
  try {{
    await browser.newContext({{
      engine: 'webkit',
      proxy: {{ server: PROXY_SERVER }},
    }});
  }} catch (e) {{
    proxyErr = e;
  }}
  expect(proxyErr).toBeTruthy();
  const code = (proxyErr as {{ code?: string }})?.code ?? '';
  const msg = String(proxyErr);
  expect(code === 'UNSUPPORTED_BY_ENGINE' || /not supported by the WebKit engine/i.test(msg)).toBe(true);
}});
"#
        );
        env.write("tests/t3a3_webkit.spec.ts", &wk_spec);
        let wk_report = env.test_json(&["tests/t3a3_webkit.spec.ts", "--browser", "webkit"]);
        assert_eq!(
            wk_report["stats"]["failed"].as_u64(),
            Some(0),
            "WebKit Track 3A-3 suite failed: {wk_report:#}"
        );
        assert_eq!(
            wk_report["stats"]["passed"].as_u64(),
            Some(3),
            "expected 3 WebKit Track 3A-3 tests to pass: {wk_report:#}"
        );
    }

    stop_proxy.store(true, Ordering::Relaxed);
    stop_origin.store(true, Ordering::Relaxed);
}
