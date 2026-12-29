//! Real-browser acceptance tests for PlayRight v1.8.0 Track 3A-1:
//! 1. Public API surface (`Page.setExtraHTTPHeaders/dispatchEvent/setChecked/tap/type`,
//!    `BrowserContext.prependListener`, `Browser.prependListener`, `Locator.describe/frameLocator`).
//! 2. `page.goBack()` & `page.goForward()` returning `Response | null` (Chromium + WebKit).
//! 3. `route.continue({ headers })` preserving wire `Cookie` and NOT resurrecting deleted headers
//!    (Chromium + WebKit).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use crate::common::RunnerEnv;

fn spawn_t3a1_server() -> (u16, Arc<AtomicBool>, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind t3a1 server");
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let page1_hits = Arc::new(AtomicUsize::new(0));
    let page1_hits_bg = Arc::clone(&page1_hits);
    listener.set_nonblocking(true).ok();

    thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let page1_hits_conn = Arc::clone(&page1_hits_bg);
                    thread::spawn(move || {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                        let mut buf = [0u8; 8192];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let mut lines = req.lines();
                        let first = lines.next().unwrap_or("");
                        let path = first.split_whitespace().nth(1).unwrap_or("/");
                        let mut headers = BTreeMap::new();
                        for line in lines {
                            if line.is_empty() {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':') {
                                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                            }
                        }

                        let (status, content_type, extra_hdrs, body) = if path == "/page1" {
                            page1_hits_conn.fetch_add(1, Ordering::Relaxed);
                            (
                                "200 OK",
                                "text/html; charset=utf-8",
                                "Cache-Control: no-store\r\nX-Page-Id: one\r\nSet-Cookie: sid=histcookie; Path=/\r\n",
                                "<!doctype html><title>Page 1</title><h1 id=\"h\">Page One</h1><a href=\"/page2\">Next</a>".to_string(),
                            )
                        } else if path == "/page2" {
                            (
                                "200 OK",
                                "text/html; charset=utf-8",
                                "Cache-Control: no-store\r\nX-Page-Id: two\r\n",
                                "<!doctype html><title>Page 2</title><h1 id=\"h\">Page Two</h1>".to_string(),
                            )
                        } else if path == "/echo" || path.starts_with("/echo?") {
                            let json = serde_json::to_string(&headers).unwrap();
                            (
                                "200 OK",
                                "application/json",
                                "Cache-Control: no-store\r\n",
                                json,
                            )
                        } else if path == "/set-httponly" {
                            (
                                "200 OK",
                                "text/html; charset=utf-8",
                                "Cache-Control: no-store\r\nSet-Cookie: secret_ho=topsecret; HttpOnly; Path=/\r\n",
                                "<!doctype html><title>Set HttpOnly</title><p id=\"ok\">cookie set</p>".to_string(),
                            )
                        } else if path == "/r1" {
                            (
                                "302 Found",
                                "text/plain",
                                "Location: /r2\r\nCache-Control: no-store\r\n",
                                String::new(),
                            )
                        } else if path == "/r2" {
                            (
                                "302 Found",
                                "text/plain",
                                "Location: /r3\r\nCache-Control: no-store\r\n",
                                String::new(),
                            )
                        } else if path == "/r3" {
                            (
                                "200 OK",
                                "text/html; charset=utf-8",
                                "Cache-Control: no-store\r\nX-Final-Hop: r3\r\n",
                                "<!doctype html><title>Redirect Final</title><h1 id=\"final\">Arrived r3</h1>".to_string(),
                            )
                        } else if path == "/iframe-inner" {
                            (
                                "200 OK",
                                "text/html; charset=utf-8",
                                "Cache-Control: no-store\r\n",
                                "<!doctype html><button id=\"inner-btn\">Inside Frame</button>".to_string(),
                            )
                        } else if path == "/controls" {
                            (
                                "200 OK",
                                "text/html; charset=utf-8",
                                "Cache-Control: no-store\r\n",
                                r#"<!doctype html>
                            <section id="wrap">
                              <input id="cb" type="checkbox" />
                              <input id="inp" type="text" />
                              <button id="ev-btn">Tap Me</button>
                              <div id="ev-log"></div>
                              <iframe id="child" src="/iframe-inner"></iframe>
                            </section>
                            <script>
                              const log = document.getElementById('ev-log');
                              document.getElementById('ev-btn').addEventListener('custom-ping', (e) => {
                                log.textContent = 'ping:' + e.detail;
                              });
                              document.getElementById('ev-btn').addEventListener('click', () => {
                                log.dataset.clicked = 'yes';
                              });
                            </script>"#
                                    .to_string(),
                            )
                        } else {
                            ("404 Not Found", "text/plain", "", "not found".to_string())
                        };

                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{extra_hdrs}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    });
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (port, stop, page1_hits)
}

fn write_t3a1_spec(dir: &Path, port: u16) -> PathBuf {
    let spec_path = dir.join("t3a1.spec.ts");
    let spec = format!(
        r#"import {{ test, expect }} from '@playwright/test';

const BASE = 'http://127.0.0.1:{port}';

test('goBack and goForward return Response on HTTP load and null on boundary, hash, and pushState', async ({{ page }}) => {{
  // Boundary before any history
  expect(await page.goBack()).toBeNull();
  expect(await page.goForward()).toBeNull();

  const r1 = await page.goto(`${{BASE}}/page1`);
  expect(r1?.status()).toBe(200);

  // Same-document #hash -> goBack() returns null
  await page.evaluate(() => {{ location.hash = '#sec1'; }});
  expect(page.url()).toContain('#sec1');
  expect(await page.goBack()).toBeNull();
  expect(page.url()).not.toContain('#sec1');

  // Same-document pushState -> goBack() returns null
  await page.evaluate(() => {{ history.pushState({{ step: 1 }}, '', '/page1?state=1'); }});
  expect(page.url()).toContain('state=1');
  expect(await page.goBack()).toBeNull();
  expect(page.url()).not.toContain('state=1');

  // Real cross-document HTTP history navigation -> real Response
  const r2 = await page.goto(`${{BASE}}/page2`);
  expect(r2?.status()).toBe(200);

  const backResp = await page.goBack();
  expect(backResp).not.toBeNull();
  expect(backResp!.status()).toBe(200);
  expect(backResp!.ok()).toBe(true);
  expect(backResp!.url()).toBe(`${{BASE}}/page1`);
  expect((await backResp!.allHeaders())['x-page-id']).toBe('one');
  expect((await backResp!.request().allHeaders()).cookie).toContain('sid=histcookie');
  expect(await backResp!.text()).toContain('Page One');

  const fwdResp = await page.goForward();
  expect(fwdResp).not.toBeNull();
  expect(fwdResp!.status()).toBe(200);
  expect(fwdResp!.ok()).toBe(true);
  expect(fwdResp!.url()).toBe(`${{BASE}}/page2`);
  expect((await fwdResp!.allHeaders())['x-page-id']).toBe('two');
  expect(await fwdResp!.text()).toContain('Page Two');

  // Boundary at end of forward history
  expect(await page.goForward()).toBeNull();
}});

test('route.continue({{ headers }}) preserves wire cookie and does not resurrect deleted headers', async ({{ page }}) => {{
  await page.goto(`${{BASE}}/page1`);
  let capturedReq: any = null;
  await page.route('**/echo', async (route) => {{
    const next = {{ ...route.request().headers() }};
    delete next['x-removed'];
    next['X-Added'] = 'added-from-route';
    capturedReq = route.request();
    await route.continue({{ headers: next }});
  }});

  const echoed = await page.evaluate(async () => {{
    const r = await fetch('/echo', {{
      headers: {{ 'x-removed': 'should-disappear', 'x-keep': 'still-here' }},
    }});
    return r.json();
  }});

  // Server actually received Cookie + X-Added + X-Keep and did NOT receive X-Removed.
  expect(echoed.cookie).toContain('sid=histcookie');
  expect(echoed['x-added']).toBe('added-from-route');
  expect(echoed['x-keep']).toBe('still-here');
  expect(echoed['x-removed']).toBeUndefined();

  // SDK request.allHeaders() matches wire truth: preserves cookie AND does not resurrect x-removed.
  expect(capturedReq).not.toBeNull();
  const wireHeaders = await capturedReq.allHeaders();
  expect(wireHeaders.cookie).toContain('sid=histcookie');
  expect(wireHeaders['x-added']).toBe('added-from-route');
  expect(wireHeaders['x-keep']).toBe('still-here');
  expect(wireHeaders['x-removed']).toBeUndefined();
}});

test('new Page, BrowserContext, Browser, and Locator APIs work end-to-end', async ({{ page, context, browser, browserName }}) => {{
  // BrowserContext.prependListener ordering
  const ctxOrder: string[] = [];
  const onConsole1 = () => ctxOrder.push('first');
  const onConsole2 = () => ctxOrder.push('prepended');
  context.on('console', onConsole1);
  context.prependListener('console', onConsole2);

  // Page.setExtraHTTPHeaders
  await page.setExtraHTTPHeaders({{ 'x-extra-page': 'from-page' }});
  await page.goto(`${{BASE}}/controls`);
  const echoed = await page.evaluate(async () => (await fetch('/echo')).json());
  expect(echoed['x-extra-page']).toBe('from-page');

  // Verify prependListener fired before on()
  await page.evaluate(() => console.log('hi'));
  await expect.poll(() => ctxOrder.slice(0, 2)).toEqual(['prepended', 'first']);
  context.off('console', onConsole1);
  context.off('console', onConsole2);

  // Page.setChecked, Page.type, Page.dispatchEvent
  await page.setChecked('#cb', true);
  await expect(page.locator('#cb')).toBeChecked();
  await page.setChecked('#cb', false);
  await expect(page.locator('#cb')).not.toBeChecked();

  await page.type('#inp', 'PlayRight');
  await expect(page.locator('#inp')).toHaveValue('PlayRight');

  await page.dispatchEvent('#ev-btn', 'custom-ping', {{ detail: 'ok42' }});
  await expect(page.locator('#ev-log')).toHaveText('ping:ok42');

  // Locator.frameLocator and Locator.describe
  const innerBtn = page.locator('#wrap').frameLocator('#child').locator('#inner-btn').describe('Inner Frame Button');
  await expect(innerBtn).toHaveText('Inside Frame');
  expect(innerBtn.toString()).toContain('Inner Frame Button');

  // Locator.describe surfaces custom description in thrown action & assertion Error.message
  const missingDescribed = page.locator('#definitely-missing-control').describe('Primary Submit Control');
  let clickErr = '';
  try {{
    await missingDescribed.click({{ timeout: 250 }});
  }} catch (err: any) {{
    clickErr = String(err?.message ?? err);
  }}
  expect(clickErr).toContain('Primary Submit Control');

  let expectErr = '';
  try {{
    await expect(missingDescribed).toBeVisible({{ timeout: 250 }});
  }} catch (err: any) {{
    expectErr = String(err?.message ?? err);
  }}
  expect(expectErr).toContain('Primary Submit Control');

  // Page.tap on touch-enabled context (Chromium + WebKit) + Browser.prependListener
  const touchCtx = await browser.newContext({{ hasTouch: true }});
  const touchPage = await touchCtx.newPage();
  await touchPage.goto(`${{BASE}}/controls`);
  await touchPage.tap('#ev-btn');
  await expect(touchPage.locator('#ev-log')).toHaveAttribute('data-clicked', 'yes');
  await touchCtx.close();

  // Browser.prependListener exists and returns browser
  const noop = () => {{}};
  expect(browser.prependListener('disconnected', noop)).toBe(browser);
  browser.off('disconnected', noop);
}});

test('goto multi-hop document redirect chain exposes redirectedFrom and redirectedTo without request listener', async ({{ page }}) => {{
  // Intentionally attach NO page.on('request') listener.
  const res = await page.goto(`${{BASE}}/r1`);
  expect(res).not.toBeNull();
  expect(res!.status()).toBe(200);
  expect(res!.url()).toBe(`${{BASE}}/r3`);
  await expect(page.locator('#final')).toHaveText('Arrived r3');

  const req3 = res!.request();
  expect(req3.url()).toBe(`${{BASE}}/r3`);
  expect(req3.redirectedTo()).toBeNull();

  const req2 = req3.redirectedFrom();
  expect(req2).not.toBeNull();
  expect(req2!.url()).toBe(`${{BASE}}/r2`);
  expect(req2!.redirectedTo()).toBe(req3);

  const req1 = req2!.redirectedFrom();
  expect(req1).not.toBeNull();
  expect(req1!.url()).toBe(`${{BASE}}/r1`);
  expect(req1!.redirectedFrom()).toBeNull();
  expect(req1!.redirectedTo()).toBe(req2);

  // Follow-up 1-hop redirect on the same page resets chain cleanly.
  const resSingle = await page.goto(`${{BASE}}/r2`);
  expect(resSingle).not.toBeNull();
  expect(resSingle!.status()).toBe(200);
  const singleFinal = resSingle!.request();
  expect(singleFinal.url()).toBe(`${{BASE}}/r3`);
  const singlePrev = singleFinal.redirectedFrom();
  expect(singlePrev).not.toBeNull();
  expect(singlePrev!.url()).toBe(`${{BASE}}/r2`);
  expect(singlePrev!.redirectedFrom()).toBeNull();
  expect(singlePrev!.redirectedTo()).toBe(singleFinal);
}});

test('goto multi-hop document redirect chain exposes redirectedFrom and redirectedTo with request listener', async ({{ page }}) => {{
  const seenDocs: any[] = [];
  page.on('request', (req) => {{
    if (req.resourceType() === 'document') seenDocs.push(req);
  }});

  const res = await page.goto(`${{BASE}}/r1`);
  expect(res).not.toBeNull();
  expect(res!.status()).toBe(200);
  expect(res!.url()).toBe(`${{BASE}}/r3`);

  const req3 = res!.request();
  const req2 = req3.redirectedFrom();
  const req1 = req2?.redirectedFrom() ?? null;
  expect(req3.url()).toBe(`${{BASE}}/r3`);
  expect(req2?.url()).toBe(`${{BASE}}/r2`);
  expect(req1?.url()).toBe(`${{BASE}}/r1`);
  expect(req1?.redirectedFrom()).toBeNull();
  expect(req1?.redirectedTo()).toBe(req2);
  expect(req2?.redirectedTo()).toBe(req3);
  expect(req3.redirectedTo()).toBeNull();

  await expect.poll(() => seenDocs.map((r) => r.url())).toEqual([
    `${{BASE}}/r1`,
    `${{BASE}}/r2`,
    `${{BASE}}/r3`,
  ]);
  expect(seenDocs[0]).toBe(req1);
  expect(seenDocs[1]).toBe(req2);
  expect(seenDocs[2]).toBe(req3);
}});

test('page.setExtraHTTPHeaders isolates sibling tabs and merges with context.setExtraHTTPHeaders', async ({{ browser }}) => {{
  const ctx = await browser.newContext();
  await ctx.setExtraHTTPHeaders({{ 'x-ctx-hdr': 'ctx-v1', 'x-shared-hdr': 'from-ctx' }});
  const p1 = await ctx.newPage();
  const p2 = await ctx.newPage();

  await p1.setExtraHTTPHeaders({{ 'X-Shared-Hdr': 'from-p1', 'x-page-only': 'only-p1' }});

  await p1.goto(`${{BASE}}/echo?tab=p1`);
  const h1 = JSON.parse(await p1.evaluate(() => document.body.innerText));
  expect(h1['x-ctx-hdr']).toBe('ctx-v1');
  expect(h1['x-shared-hdr']).toBe('from-p1');
  expect(h1['x-page-only']).toBe('only-p1');

  await p2.goto(`${{BASE}}/echo?tab=p2`);
  const h2 = JSON.parse(await p2.evaluate(() => document.body.innerText));
  expect(h2['x-ctx-hdr']).toBe('ctx-v1');
  expect(h2['x-shared-hdr']).toBe('from-ctx');
  expect(h2['x-page-only']).toBeUndefined();

  // Updating context headers preserves p1's page overrides while updating p2.
  await ctx.setExtraHTTPHeaders({{ 'x-ctx-hdr': 'ctx-v2', 'x-shared-hdr': 'from-ctx-v2' }});
  const h1Fetch = await p1.evaluate(async () => (await fetch('/echo?f=1')).json());
  expect(h1Fetch['x-ctx-hdr']).toBe('ctx-v2');
  expect(h1Fetch['x-shared-hdr']).toBe('from-p1');
  expect(h1Fetch['x-page-only']).toBe('only-p1');

  const h2Fetch = await p2.evaluate(async () => (await fetch('/echo?f=2')).json());
  expect(h2Fetch['x-ctx-hdr']).toBe('ctx-v2');
  expect(h2Fetch['x-shared-hdr']).toBe('from-ctx-v2');
  expect(h2Fetch['x-page-only']).toBeUndefined();

  await ctx.close();
}});

test('offline context fails page.goto to loopback fast with ERR_INTERNET_DISCONNECTED', async ({{ browser }}) => {{
  const ctx = await browser.newContext({{ offline: true }});
  const p = await ctx.newPage();
  const t0 = Date.now();
  let errMsg = '';
  try {{
    await p.goto(`${{BASE}}/page1`, {{ timeout: 10000 }});
  }} catch (err: any) {{
    errMsg = String(err?.message ?? err);
  }}
  const elapsed = Date.now() - t0;
  expect(errMsg).toMatch(/ERR_INTERNET_DISCONNECTED/i);
  expect(elapsed).toBeLessThan(5000);
  await ctx.close();
}});

test('credentials omit does not fabricate HttpOnly cookies and Set-Cookie does not leak into its own request', async ({{ browser }}) => {{
  const ctx = await browser.newContext();
  const p = await ctx.newPage();

  // Fresh context: /set-httponly sets HttpOnly cookie, so the initial request MUST NOT report it.
  const firstResp = await p.goto(`${{BASE}}/set-httponly`);
  expect(firstResp).not.toBeNull();
  expect(firstResp!.status()).toBe(200);
  const firstReqHdrs = await firstResp!.request().allHeaders();
  expect(firstReqHdrs.cookie ?? '').not.toContain('secret_ho');

  // fetch with credentials: 'omit' must NOT send or fabricate the HttpOnly cookie.
  const omitRespPromise = p.waitForResponse((r) => r.url().includes('/echo?omit=1'));
  const omitEcho = await p.evaluate(async () => {{
    const r = await fetch('/echo?omit=1', {{ credentials: 'omit' }});
    return r.json();
  }});
  const omitResp = await omitRespPromise;
  expect(omitEcho.cookie).toBeUndefined();
  const omitReqHdrs = await omitResp.request().allHeaders();
  expect(omitReqHdrs.cookie ?? '').not.toContain('secret_ho');

  // Same-origin fetch with default credentials DOES send and report the HttpOnly cookie.
  const inclRespPromise = p.waitForResponse((r) => r.url().includes('/echo?incl=1'));
  const inclEcho = await p.evaluate(async () => {{
    const r = await fetch('/echo?incl=1', {{ credentials: 'same-origin' }});
    return r.json();
  }});
  const inclResp = await inclRespPromise;
  expect(inclEcho.cookie).toContain('secret_ho=topsecret');
  const inclReqHdrs = await inclResp.request().allHeaders();
  expect(inclReqHdrs.cookie).toContain('secret_ho=topsecret');

  await ctx.close();
}});
"#
    );
    std::fs::write(&spec_path, spec).expect("write t3a1 spec");
    spec_path
}

#[test]
fn t3a1_api_history_and_route_cookie_parity_chromium() {
    let env = RunnerEnv::with_shared_daemon("pr-v180-t3a1", "chromium");
    let (port, stop, page1_hits) = spawn_t3a1_server();
    env.write(
        "playwright.config.ts",
        "import { defineConfig } from '@playwright/test';\nexport default defineConfig({ testDir: '.', fullyParallel: true, workers: 3 });\n",
    );
    let spec = write_t3a1_spec(&env.project_dir, port);

    let out = env
        .command(&["test", "--workers=3", "--browser=chromium", spec.to_str().unwrap()])
        .output()
        .expect("run t3a1 spec on chromium");

    stop.store(true, Ordering::Relaxed);
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success(),
        "T3A-1 Chromium acceptance failed (page1_hits={}):\n{combined}",
        page1_hits.load(Ordering::Relaxed)
    );
    assert!(
        page1_hits.load(Ordering::Relaxed) >= 3,
        "expected real HTTP reload of /page1 on goBack (got {} hits)",
        page1_hits.load(Ordering::Relaxed)
    );
}

#[cfg(target_os = "macos")]
#[test]
fn t3a1_api_history_and_route_cookie_parity_webkit() {
    let env = RunnerEnv::with_shared_daemon("pr-v180-t3a1-wk", "webkit");
    let (port, stop, page1_hits) = spawn_t3a1_server();
    env.write(
        "playwright.config.ts",
        "import { defineConfig } from '@playwright/test';\nexport default defineConfig({ testDir: '.', fullyParallel: true, workers: 3 });\n",
    );
    let spec = write_t3a1_spec(&env.project_dir, port);

    let out = env
        .command(&["test", "--workers=3", "--browser=webkit", spec.to_str().unwrap()])
        .output()
        .expect("run t3a1 spec on webkit");

    stop.store(true, Ordering::Relaxed);
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success(),
        "T3A-1 WebKit acceptance failed (page1_hits={}):\n{combined}",
        page1_hits.load(Ordering::Relaxed)
    );
    assert!(
        page1_hits.load(Ordering::Relaxed) >= 3,
        "expected real HTTP reload of /page1 on goBack (got {} hits)",
        page1_hits.load(Ordering::Relaxed)
    );
}
