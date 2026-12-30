//! Wave 2 (Remaining Option Parity) dual-engine (Chromium + macOS WebKit) acceptance tests:
//! 1. `page.waitForURL` with `waitUntil: 'commit' | 'domcontentloaded' | 'load' | 'networkidle'`
//!    on slow-streaming HTML + slow image + slow fetch AND on SPA `history.pushState` / `#hash`.
//! 2. `browser.newContext({ bypassCSP: true })` & `test.use({ bypassCSP: true })` on Chromium
//!    (primary page, child `newPage()`, and iframe) and `UnsupportedByEngine` rejection on WebKit.
//! 3. `browser.newContext({ serviceWorkers: 'block' })` & `test.use({ serviceWorkers: 'block' })`,
//!    invalid value rejection, and clean WebKit handling.
//! 4. `browser.newContext({ strictSelectors: true })` & `test.use({ strictSelectors: true })`,
//!    `{ strict: false }` overrides, and `page.$$` remaining unaffected.
//! 5. `playwright.config.ts` `use: { proxy, httpCredentials, userAgent, clientCertificates }`
//!    forwarding into `request` fixture and fail-closed `UnsupportedByEngine` on `{ page }` when
//!    `use.clientCertificates` is non-empty.

use std::io::Write;
use std::net::TcpStream;
use std::time::Duration;

use crate::common::{
    assert_passed_on_all_engines, engines, find_test, read_http_request, respond, respond_bytes,
    respond_extra, start_http_server, start_raw_server, RunnerEnv,
};

const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

#[test]
fn wave2_wait_for_url_wait_until_modes_and_spa() {
    let base = start_http_server(|socket, req| {
        let html = "text/html; charset=utf-8";
        match req.path.as_str() {
            "/start" => respond(
                socket,
                "200 OK",
                html,
                "<!doctype html><title>Start</title><div id=\"s\">start</div>",
            ),
            "/slow-stream" => {
                let part1 = "<!doctype html><title>Stream</title>\
                    <script>window.__loaded = false; window.addEventListener('load', () => { window.__loaded = true; });</script>\
                    <h1 id=\"head\">Head</h1>";
                let part2 = "<div id=\"tail\">Tail</div><img src=\"/slow-img.png\">";
                let total_len = part1.len() + part2.len();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {html}\r\nContent-Length: {total_len}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
                );
                let _ = socket.write_all(head.as_bytes());
                let _ = socket.write_all(part1.as_bytes());
                let _ = socket.flush();
                std::thread::sleep(Duration::from_millis(450));
                let _ = socket.write_all(part2.as_bytes());
                let _ = socket.flush();
            }
            "/slow-img-page" => respond_extra(
                socket,
                "200 OK",
                html,
                "Cache-Control: no-store\r\n",
                "<!doctype html><title>SlowImg</title>\
                 <script>\
                   window.__dcl = false;\
                   window.__loaded = false;\
                   document.addEventListener('DOMContentLoaded', () => { window.__dcl = true; });\
                   window.addEventListener('load', () => { window.__loaded = true; });\
                 </script>\
                 <h1 id=\"ready\">Ready</h1>\
                 <img src=\"/slow-img.png\">",
            ),
            "/slow-img.png" => {
                std::thread::sleep(Duration::from_millis(850));
                respond_bytes(
                    socket,
                    "200 OK",
                    "image/png",
                    "Cache-Control: no-store\r\n",
                    TINY_PNG,
                );
            }
            "/slow-net-page" => respond_extra(
                socket,
                "200 OK",
                html,
                "Cache-Control: no-store\r\n",
                "<!doctype html><title>SlowNet</title>\
                 <div id=\"net\">net</div>\
                 <script>\
                   window.__apiText = '';\
                   fetch('/slow-api').then((r) => r.text()).then((t) => { window.__apiText = t; });\
                 </script>",
            ),
            "/slow-api" => {
                std::thread::sleep(Duration::from_millis(500));
                respond_extra(
                    socket,
                    "200 OK",
                    "text/plain",
                    "Cache-Control: no-store\r\n",
                    "api-ok",
                );
            }
            "/favicon.ico" => respond(socket, "204 No Content", "image/x-icon", ""),
            _ => respond(socket, "404 Not Found", "text/plain", "not found"),
        }
    });

    let env = RunnerEnv::with_shared_engines("pr-w2", "waiturl", Some(&base));
    env.write(
        "tests/wave2-wait-for-url.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test('page.waitForURL honors commit, domcontentloaded, load, networkidle, and SPA updates', async ({ page }) => {
  await page.goto('/start');

  // 1. commit: resolves before slow-stream tail + slow image finish (>= 1300ms total load).
  const tCommit = Date.now();
  await page.evaluate(() => {
    setTimeout(() => { window.location.href = '/slow-stream'; }, 30);
  });
  await page.waitForURL('**/slow-stream', { waitUntil: 'commit', timeout: 8000 });
  const commitElapsed = Date.now() - tCommit;
  expect(page.url()).toMatch(/\/slow-stream$/);
  expect(commitElapsed).toBeLessThan(1150);

  // 2. domcontentloaded: resolves after DOMContentLoaded but before slow 850ms image triggers load.
  await page.goto('/start');
  await page.evaluate(() => {
    setTimeout(() => { window.location.href = '/slow-img-page?mode=dcl'; }, 30);
  });
  await page.waitForURL('**/slow-img-page?mode=dcl', { waitUntil: 'domcontentloaded', timeout: 8000 });
  const dclState = await page.evaluate(() => ({
    dcl: Boolean((window as any).__dcl),
    loaded: Boolean((window as any).__loaded),
  }));
  expect(dclState.dcl).toBe(true);
  expect(dclState.loaded).toBe(false);

  // 3. load: waits for the slow 850ms image and load event.
  await page.goto('/start');
  await page.evaluate(() => {
    setTimeout(() => { window.location.href = '/slow-img-page?mode=load'; }, 30);
  });
  await page.waitForURL('**/slow-img-page?mode=load', { waitUntil: 'load', timeout: 8000 });
  const loadState = await page.evaluate(() => ({
    dcl: Boolean((window as any).__dcl),
    loaded: Boolean((window as any).__loaded),
  }));
  expect(loadState.dcl).toBe(true);
  expect(loadState.loaded).toBe(true);

  // 4. networkidle: waits for slow 500ms background fetch to finish and quiet window to elapse.
  await page.goto('/start');
  await page.evaluate(() => {
    setTimeout(() => { window.location.href = '/slow-net-page'; }, 30);
  });
  await page.waitForURL('**/slow-net-page', { waitUntil: 'networkidle', timeout: 8000 });
  expect(await page.evaluate(() => (window as any).__apiText)).toBe('api-ok');

  // 5. SPA history.pushState & #hash updates resolve cleanly with waitUntil.
  await page.goto('/start');
  await page.evaluate(() => {
    setTimeout(() => { history.pushState({}, '', '/spa/route-1'); }, 30);
  });
  await page.waitForURL('**/spa/route-1', { waitUntil: 'load', timeout: 5000 });
  expect(page.url()).toMatch(/\/spa\/route-1$/);

  await page.evaluate(() => {
    setTimeout(() => { window.location.hash = '#section-2'; }, 30);
  });
  await page.waitForURL('**/*#section-2', { waitUntil: 'domcontentloaded', timeout: 5000 });
  expect(page.url()).toMatch(/\/spa\/route-1#section-2$/);
});
"#,
    );

    let report = env.test_json(&["tests/wave2-wait-for-url.spec.ts"]);
    assert_passed_on_all_engines(
        &report,
        &["page.waitForURL honors commit, domcontentloaded, load, networkidle, and SPA updates"],
    );
}

#[test]
fn wave2_bypass_csp_context_child_iframe_and_webkit_rejection() {
    let base = start_http_server(|socket, req| {
        let html = "text/html; charset=utf-8";
        let csp = "Content-Security-Policy: script-src 'none'\r\n";
        match req.path.as_str() {
            "/csp" => respond_extra(
                socket,
                "200 OK",
                html,
                csp,
                "<!doctype html><title>CSP</title>\
                 <div id=\"out\">init</div>\
                 <iframe id=\"sub\" name=\"sub\" src=\"/csp-frame\"></iframe>",
            ),
            "/csp-frame" => respond_extra(
                socket,
                "200 OK",
                html,
                csp,
                "<!doctype html><title>CSPFrame</title><div id=\"fout\">finit</div>",
            ),
            "/helper.js" => respond(
                socket,
                "200 OK",
                "application/javascript; charset=utf-8",
                "window.__externalScriptRan = true;",
            ),
            "/favicon.ico" => respond(socket, "204 No Content", "image/x-icon", ""),
            _ => respond(socket, "404 Not Found", "text/plain", "not found"),
        }
    });

    let env = RunnerEnv::with_shared_engines("pr-w2", "csp", Some(&base));
    env.write(
        "tests/wave2-bypass-csp-ctx.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test('browser.newContext({ bypassCSP: true }) bypasses CSP on Chromium/Linux WebKit and rejects on macOS WebKit', async ({ browser, browserName }) => {
  if (browserName === 'webkit' && process.platform === 'darwin') {
    let caught: unknown = null;
    try {
      await browser.newContext({ bypassCSP: true });
    } catch (err) {
      caught = err;
    }
    expect(caught).not.toBeNull();
    expect(String(caught)).toMatch(/not supported by the WebKit engine|UnsupportedByEngine/i);
    return;
  }

  // Anti-false-pass control: default context blocks inline <script> and external <script src>
  // under `Content-Security-Policy: script-src 'none'`.
  const controlCtx = await browser.newContext();
  const controlPage = await controlCtx.newPage();
  await controlPage.goto('/csp');
  const blocked = await controlPage.evaluate(async () => {
    const inlineEl = document.createElement('script');
    inlineEl.textContent = 'window.__blockedInline = 1;';
    document.head.appendChild(inlineEl);
    const extEl = document.createElement('script');
    const extBlocked = await new Promise<boolean>((resolve) => {
      extEl.onload = () => resolve(false);
      extEl.onerror = () => resolve(true);
      extEl.src = '/helper.js';
      document.head.appendChild(extEl);
      setTimeout(() => resolve(!(window as any).__externalScriptRan), 300);
    });
    return {
      inline: (window as any).__blockedInline ?? null,
      extRan: Boolean((window as any).__externalScriptRan),
      extBlocked,
    };
  });
  expect(blocked.inline).toBeNull();
  expect(blocked.extRan).toBe(false);
  expect(blocked.extBlocked).toBe(true);
  await controlCtx.close();

  // With bypassCSP: true, primary page, child newPage(), and iframe all bypass script-src 'none'.
  const ctx = await browser.newContext({ bypassCSP: true });
  const page = await ctx.newPage();
  await page.goto('/csp');

  await page.addScriptTag({ content: 'window.__cspInline = 42;' });
  await page.addScriptTag({ url: '/helper.js' });
  expect(await page.evaluate(() => (window as any).__cspInline)).toBe(42);
  expect(await page.evaluate(() => (window as any).__externalScriptRan)).toBe(true);
  expect(await page.evaluate(() => (0, eval)('2 + 3'))).toBe(5);

  // Child page created via context.newPage() inherits bypassCSP.
  const child = await ctx.newPage();
  await child.goto('/csp');
  await child.addScriptTag({ content: 'window.__childInline = 99;' });
  expect(await child.evaluate(() => (window as any).__childInline)).toBe(99);
  expect(await child.evaluate(() => (0, eval)('6 + 7'))).toBe(13);
  await child.close();

  // Iframe inside primary page also bypasses script-src 'none'.
  await expect
    .poll(() => page.frame({ name: 'sub' })?.url() ?? '', { timeout: 5000 })
    .toContain('/csp-frame');
  const sub = page.frame({ name: 'sub' })!;
  const frameRes = await sub.evaluate(() => {
    const s = document.createElement('script');
    s.textContent = 'window.__frameInline = 77;';
    document.head.appendChild(s);
    return {
      inline: (window as any).__frameInline,
      evalVal: (0, eval)('3 + 4'),
    };
  });
  expect(frameRes).toEqual({ inline: 77, evalVal: 7 });

  await ctx.close();
});
"#,
    );

    let ctx_report = env.test_json(&["tests/wave2-bypass-csp-ctx.spec.ts"]);
    assert_passed_on_all_engines(
        &ctx_report,
        &["browser.newContext({ bypassCSP: true }) bypasses CSP on Chromium/Linux WebKit and rejects on macOS WebKit"],
    );

    // Also verify `test.use({ bypassCSP: true })`: passes on Chromium, rejects on WebKit.
    env.write(
        "tests/wave2-bypass-csp-use.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test.use({ bypassCSP: true });

test('test.use({ bypassCSP: true }) allows inline eval under CSP', async ({ page }) => {
  await page.goto('/csp');
  await page.addScriptTag({ content: 'window.__useInline = 123;' });
  expect(await page.evaluate(() => (window as any).__useInline)).toBe(123);
  expect(await page.evaluate(() => (0, eval)('10 + 5'))).toBe(15);
});
"#,
    );
    let use_report = env.test_json(&["tests/wave2-bypass-csp-use.spec.ts"]);
    let tests = use_report["tests"].as_array().expect("tests array");
    for &engine in engines() {
        let entry = tests
            .iter()
            .find(|t| t["projectName"] == engine || t["engine"] == engine)
            .unwrap_or_else(|| panic!("missing result for engine {engine}: {use_report:#}"));
        if engine == "chromium" || (engine == "webkit" && cfg!(target_os = "linux")) {
            assert_eq!(entry["status"], "passed", "{engine} bypassCSP use failed: {entry:#}");
        } else if engine == "webkit" {
            assert_eq!(
                entry["status"], "failed",
                "webkit test.use(bypassCSP: true) must fail closed on macOS WKWebView: {entry:#}"
            );
            let msg = entry["errorMessage"].as_str().unwrap_or("");
            assert!(
                msg.contains("bypassCSP") || msg.contains("not supported by the WebKit engine"),
                "unexpected webkit bypassCSP error: {msg}"
            );
        }
    }
}

#[test]
fn wave2_service_workers_block_and_validation() {
    let base = start_http_server(|socket, req| match req.path.as_str() {
        "/sw-page" => respond(
            socket,
            "200 OK",
            "text/html; charset=utf-8",
            "<!doctype html><title>SWPage</title><p id=\"ok\">sw-ready</p>",
        ),
        "/sw.js" => respond(
            socket,
            "200 OK",
            "application/javascript; charset=utf-8",
            "self.addEventListener('install', () => self.skipWaiting());",
        ),
        "/favicon.ico" => respond(socket, "204 No Content", "image/x-icon", ""),
        _ => respond(socket, "404 Not Found", "text/plain", "not found"),
    });

    let env = RunnerEnv::with_shared_engines("pr-w2", "sw", Some(&base));
    env.write(
        "tests/wave2-service-workers.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test('browser.newContext({ serviceWorkers: "block" }) blocks registration and validates value', async ({ browser, browserName }) => {
  const ctx = await browser.newContext({ serviceWorkers: 'block' });
  const page = await ctx.newPage();
  await page.goto('/sw-page');
  await expect(page.locator('#ok')).toHaveText('sw-ready');

  const res = await page.evaluate(async () => {
    if (!('serviceWorker' in navigator) || !navigator.serviceWorker) {
      return { exposed: false, rejected: false, name: '', message: '' };
    }
    try {
      await navigator.serviceWorker.register('/sw.js');
      return { exposed: true, rejected: false, name: '', message: '' };
    } catch (err: any) {
      return {
        exposed: true,
        rejected: true,
        name: String(err?.name ?? ''),
        message: String(err?.message ?? err),
      };
    }
  });

  if (browserName === 'chromium') {
    expect(res.exposed).toBe(true);
    expect(res.rejected).toBe(true);
    expect(res.name).toBe('SecurityError');
    expect(await ctx.serviceWorkers()).toEqual([]);
  } else if (res.exposed) {
    expect(res.rejected).toBe(true);
    expect(res.name).toBe('SecurityError');
  }

  // Synchronous about:blank iframe cannot bypass serviceWorkers: 'block' via contentWindow.
  const iframeRes = await page.evaluate(async () => {
    if (!('serviceWorker' in navigator) || !navigator.serviceWorker) {
      return { exposed: false, rejected: false, name: '', message: '' };
    }
    const f = document.createElement('iframe');
    document.body.appendChild(f);
    try {
      const win = f.contentWindow as any;
      if (!win || !win.ServiceWorkerContainer?.prototype?.register) {
        return { exposed: false, rejected: false, name: '', message: '' };
      }
      await win.ServiceWorkerContainer.prototype.register.call(navigator.serviceWorker, '/sw.js');
      return { exposed: true, rejected: false, name: '', message: '' };
    } catch (err: any) {
      return {
        exposed: true,
        rejected: true,
        name: String(err?.name ?? ''),
        message: String(err?.message ?? err),
      };
    } finally {
      f.remove();
    }
  });

  if (browserName === 'chromium') {
    expect(iframeRes.exposed).toBe(true);
    expect(iframeRes.rejected).toBe(true);
    expect(iframeRes.name).toBe('SecurityError');
    expect(await ctx.serviceWorkers()).toEqual([]);
  } else if (iframeRes.exposed) {
    expect(iframeRes.rejected).toBe(true);
    expect(iframeRes.name).toBe('SecurityError');
  }

  // Also verify contentDocument.defaultView path without accessing contentWindow first.
  const docIframeRes = await page.evaluate(async () => {
    if (!('serviceWorker' in navigator) || !navigator.serviceWorker) {
      return { exposed: false, rejected: false, name: '' };
    }
    const f = document.createElement('iframe');
    document.body.appendChild(f);
    try {
      const win = f.contentDocument?.defaultView as any;
      if (!win || !win.ServiceWorkerContainer?.prototype?.register) {
        return { exposed: false, rejected: false, name: '' };
      }
      await win.ServiceWorkerContainer.prototype.register.call(navigator.serviceWorker, '/sw.js');
      return { exposed: true, rejected: false, name: '' };
    } catch (err: any) {
      return { exposed: true, rejected: true, name: String(err?.name ?? '') };
    } finally {
      f.remove();
    }
  });

  if (browserName === 'chromium') {
    expect(docIframeRes.exposed).toBe(true);
    expect(docIframeRes.rejected).toBe(true);
    expect(docIframeRes.name).toBe('SecurityError');
    expect(await ctx.serviceWorkers()).toEqual([]);
  } else if (docIframeRes.exposed) {
    expect(docIframeRes.rejected).toBe(true);
    expect(docIframeRes.name).toBe('SecurityError');
  }
  await ctx.close();

  // Invalid serviceWorkers value fails cleanly.
  let badErr: unknown = null;
  try {
    await browser.newContext({ serviceWorkers: 'bogus' as any });
  } catch (err) {
    badErr = err;
  }
  expect(badErr).not.toBeNull();
  expect(String(badErr)).toMatch(/serviceWorkers|invalid/i);
});

test.describe('with test.use({ serviceWorkers: "block" })', () => {
  test.use({ serviceWorkers: 'block' });

  test('test.use({ serviceWorkers: "block" }) blocks service worker registration', async ({ page, context, browserName }) => {
    await page.goto('/sw-page');
    await expect(page.locator('#ok')).toHaveText('sw-ready');

    const res = await page.evaluate(async () => {
      if (!('serviceWorker' in navigator) || !navigator.serviceWorker) {
        return { exposed: false, rejected: false, name: '' };
      }
      try {
        await navigator.serviceWorker.register('/sw.js');
        return { exposed: true, rejected: false, name: '' };
      } catch (err: any) {
        return { exposed: true, rejected: true, name: String(err?.name ?? '') };
      }
    });

    if (browserName === 'chromium') {
      expect(res.exposed).toBe(true);
      expect(res.rejected).toBe(true);
      expect(res.name).toBe('SecurityError');
      expect(await context.serviceWorkers()).toEqual([]);
    } else if (res.exposed) {
      expect(res.rejected).toBe(true);
      expect(res.name).toBe('SecurityError');
    }
  });
});
"#,
    );

    let report = env.test_json(&["tests/wave2-service-workers.spec.ts"]);
    assert_passed_on_all_engines(
        &report,
        &[
            "browser.newContext({ serviceWorkers: \"block\" }) blocks registration and validates value",
            "test.use({ serviceWorkers: \"block\" }) blocks service worker registration",
        ],
    );
}

#[test]
fn wave2_strict_selectors_context_and_use_override() {
    let base = start_http_server(|socket, req| {
        let html = "text/html; charset=utf-8";
        match req.path.as_str() {
            "/strict" => respond(
                socket,
                "200 OK",
                html,
                "<!doctype html><title>Strict</title>\
                 <button class=\"dup\" onclick=\"window.__clicked=(window.__clicked||0)+1\">One</button>\
                 <button class=\"dup\" onclick=\"window.__clicked=(window.__clicked||0)+1\">Two</button>\
                 <input class=\"dupin\" value=\"a\" />\
                 <input class=\"dupin\" value=\"b\" />\
                 <div class=\"dupsrc\" draggable=\"true\" style=\"width:40px;height:40px\">S1</div>\
                 <div class=\"dupsrc\" draggable=\"true\" style=\"width:40px;height:40px\">S2</div>\
                 <div id=\"drop\" style=\"width:60px;height:60px\">Drop</div>\
                 <iframe name=\"sf\" src=\"/strict-frame\"></iframe>",
            ),
            "/strict-frame" => respond(
                socket,
                "200 OK",
                html,
                "<!doctype html><button class=\"fdup\">F1</button><button class=\"fdup\">F2</button>",
            ),
            "/favicon.ico" => respond(socket, "204 No Content", "image/x-icon", ""),
            _ => respond(socket, "404 Not Found", "text/plain", "not found"),
        }
    });

    let env = RunnerEnv::with_shared_engines("pr-w2", "strict", Some(&base));
    env.write(
        "tests/wave2-strict-selectors.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';
import type { Page } from '@crewkit/playright';

async function expectStrictViolation(promise: Promise<unknown>): Promise<void> {
  let caught: unknown = null;
  try {
    await promise;
  } catch (err) {
    caught = err;
  }
  expect(caught).not.toBeNull();
  expect(String(caught)).toMatch(/strict mode violation/i);
}

async function verifyStrictBehavior(page: Page): Promise<void> {
  await page.goto('/strict');
  await expect
    .poll(() => page.frame({ name: 'sf' })?.url() ?? '', { timeout: 5000 })
    .toContain('/strict-frame');
  const frame = page.frame({ name: 'sf' })!;

  await expectStrictViolation(page.click('.dup', { timeout: 3000 }));
  await expectStrictViolation(page.fill('.dupin', 'hi', { timeout: 3000 }));
  await expectStrictViolation(page.waitForSelector('.dup', { timeout: 3000 }));
  await expectStrictViolation(page.$('.dup'));
  await expectStrictViolation(page.$eval('.dup', (el) => el.textContent));
  await expectStrictViolation(page.dragAndDrop('.dupsrc', '#drop', { timeout: 3000 }));
  await expectStrictViolation(frame.click('.fdup', { timeout: 3000 }));

  // Explicit { strict: false } overrides context strictSelectors: true.
  await page.click('.dup', { strict: false });
  expect(await page.evaluate(() => (window as any).__clicked)).toBe(1);
  await page.fill('.dupin', 'ok', { strict: false });
  const waited = await page.waitForSelector('.dup', { strict: false, timeout: 3000 });
  expect(waited).not.toBeNull();
  await waited!.dispose();
  const single = await page.$('.dup', { strict: false });
  expect(single).not.toBeNull();
  await single!.dispose();

  // page.$$ is unaffected by strictSelectors: true.
  const all = await page.$$('.dup');
  expect(all.length).toBe(2);
  for (const h of all) {
    await h.dispose();
  }
}

test('browser.newContext({ strictSelectors: true }) enforces strict mode and allows strict: false override', async ({ browser }) => {
  const ctx = await browser.newContext({ strictSelectors: true });
  const page = await ctx.newPage();
  await verifyStrictBehavior(page);
  await ctx.close();
});

test.describe('with test.use({ strictSelectors: true })', () => {
  test.use({ strictSelectors: true });

  test('test.use({ strictSelectors: true }) enforces strict mode on fixture page', async ({ page }) => {
    await verifyStrictBehavior(page);
  });
});
"#,
    );

    let report = env.test_json(&["tests/wave2-strict-selectors.spec.ts"]);
    assert_passed_on_all_engines(
        &report,
        &[
            "browser.newContext({ strictSelectors: true }) enforces strict mode and allows strict: false override",
            "test.use({ strictSelectors: true }) enforces strict mode on fixture page",
        ],
    );
}

#[test]
fn wave2_config_use_request_forwarding_and_client_certificates_guard() {
    let expected_auth = "Basic YWxpY2U6czNjcjN0";
    let target = start_http_server(move |socket, req| match req.path.as_str() {
        "/api/check" => {
            if req.headers.get("authorization").map(String::as_str) != Some(expected_auth) {
                respond_extra(
                    socket,
                    "401 Unauthorized",
                    "text/plain",
                    "WWW-Authenticate: Basic realm=\"w2\"\r\n",
                    "unauthorized",
                );
                return;
            }
            let payload = serde_json::json!({
                "ua": req.headers.get("user-agent").cloned().unwrap_or_default(),
                "viaProxy": req.headers.get("x-via-proxy").cloned().unwrap_or_default(),
                "auth": "ok",
            });
            respond(socket, "200 OK", "application/json", &payload.to_string());
        }
        "/plain" => respond(socket, "200 OK", "text/plain", "plain-ok"),
        _ => respond(socket, "404 Not Found", "text/plain", "not found"),
    });

    // Minimal HTTP forward proxy that adds `X-Via-Proxy: yes` before forwarding to target.
    let target_host_port = target
        .strip_prefix("http://")
        .expect("http target url")
        .to_string();
    let proxy_url = start_raw_server(move |mut client| {
        let Some(req) = read_http_request(&mut client) else {
            return;
        };
        let (upstream_addr, origin_path) = if let Some(rest) = req.raw_path.strip_prefix("http://")
        {
            match rest.find('/') {
                Some(idx) => (rest[..idx].to_string(), rest[idx..].to_string()),
                None => (rest.to_string(), "/".to_string()),
            }
        } else {
            (target_host_port.clone(), req.raw_path.clone())
        };
        let Ok(mut upstream) = TcpStream::connect(&upstream_addr) else {
            respond(&mut client, "502 Bad Gateway", "text/plain", "bad gateway");
            return;
        };
        let mut out = format!("{} {} HTTP/1.1\r\n", req.method, origin_path);
        for (k, v) in &req.headers {
            if k == "proxy-connection" || k == "connection" {
                continue;
            }
            out.push_str(k);
            out.push_str(": ");
            out.push_str(v);
            out.push_str("\r\n");
        }
        out.push_str("X-Via-Proxy: yes\r\nConnection: close\r\n\r\n");
        let _ = upstream.write_all(out.as_bytes());
        let _ = upstream.flush();
        let _ = std::io::copy(&mut upstream, &mut client);
    });

    let env = RunnerEnv::with_shared_daemon("pr-w2", "cfg");
    env.write(
        "playwright.config.ts",
        &format!(
            r#"import {{ defineConfig }} from '@crewkit/playright';

export default defineConfig({{
  testDir: './tests',
  workers: 1,
  projects: [
    {{
      name: 'api-config',
      use: {{
        engine: 'chromium',
        baseURL: '{target}',
        proxy: {{ server: '{proxy_url}' }},
        httpCredentials: {{ username: 'alice', password: 's3cr3t' }},
        userAgent: 'Wave2ConfigUA/1.0',
      }},
    }},
    {{
      name: 'mtls-config',
      use: {{
        engine: 'chromium',
        baseURL: '{target}',
        clientCertificates: [
          {{
            origin: 'https://mtls.example.invalid',
            cert: Buffer.from('-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n'),
            key: Buffer.from('-----BEGIN PRIVATE KEY-----\nMIIB\n-----END PRIVATE KEY-----\n'),
          }},
        ],
      }},
    }},
  ],
}});
"#
        ),
    );

    env.write(
        "tests/wave2-config-api.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test('playwright.config.ts use.{proxy, httpCredentials, userAgent} forwards into request fixture', async ({ request }) => {
  const resp = await request.get('/api/check');
  expect(resp.status()).toBe(200);
  const body = await resp.json();
  expect(body).toEqual({
    ua: 'Wave2ConfigUA/1.0',
    viaProxy: 'yes',
    auth: 'ok',
  });
});
"#,
    );

    env.write(
        "tests/wave2-config-mtls.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';

test('use.clientCertificates works on request fixture without browser error', async ({ request }) => {
  const resp = await request.get('/plain');
  expect(resp.status()).toBe(200);
  expect(await resp.text()).toBe('plain-ok');
});

test('non-empty use.clientCertificates rejects with UnsupportedByEngine on page fixture', async ({ page }) => {
  await page.goto('/plain');
});
"#,
    );

    let api_report = env.test_json(&["--project", "api-config", "tests/wave2-config-api.spec.ts"]);
    let api_test = find_test(
        &api_report,
        "playwright.config.ts use.{proxy, httpCredentials, userAgent} forwards into request fixture",
    );
    assert_eq!(api_test["status"], "passed", "api-config failed: {api_report:#}");

    let mtls_report = env.test_json(&["--project", "mtls-config", "tests/wave2-config-mtls.spec.ts"]);
    let req_test = find_test(
        &mtls_report,
        "use.clientCertificates works on request fixture without browser error",
    );
    assert_eq!(req_test["status"], "passed", "mtls request test failed: {mtls_report:#}");

    let page_test = find_test(
        &mtls_report,
        "non-empty use.clientCertificates rejects with UnsupportedByEngine on page fixture",
    );
    assert_eq!(
        page_test["status"], "failed",
        "non-empty use.clientCertificates must reject on page fixture: {mtls_report:#}"
    );
    let err_msg = page_test["errorMessage"].as_str().unwrap_or("");
    assert!(
        err_msg.contains("clientCertificates")
            || err_msg.contains("UnsupportedByEngine")
            || err_msg.to_ascii_lowercase().contains("not supported"),
        "unexpected clientCertificates page fixture error: {err_msg}"
    );
}
