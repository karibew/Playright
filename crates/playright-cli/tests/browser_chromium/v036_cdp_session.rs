//! `browserContext.newCDPSession(page)` (issue #14): a raw Chrome DevTools Protocol session
//! attached to the page's target, with `send`, `on` / `once` / `off` and `detach`, as in
//! Playwright (Chromium only; on WebKit it rejects with a clear error).
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use crate::common::{
    assert_passed_on_all_engines_exact as assert_all_passed, respond, start_http_server, RunnerEnv,
};

fn start_server() -> String {
    start_http_server(|socket, req| {
        let (status, ctype, body) = match req.path.as_str() {
            "/plain" => ("200 OK", "text/html; charset=utf-8", "<!doctype html><title>plain</title><p>plain</p>"),
            "/ping" => ("200 OK", "text/plain", "pong"),
            "/favicon.ico" => ("204 No Content", "image/x-icon", ""),
            _ => ("404 Not Found", "text/plain", "not found"),
        };
        respond(socket, status, ctype, body);
    })
}

fn new_env(name: &str, base: &str) -> RunnerEnv {
    RunnerEnv::with_shared_engines("pr-v036cdp", name, Some(base))
}

const CDP_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

// The reproduction of issue #14, verbatim on Chromium.
test('context.newCDPSession', async ({ page, browserName }) => {
  await page.goto('/plain');
  if (browserName !== 'chromium') {
    let message = '';
    try { await page.context().newCDPSession(page); } catch (e) { message = String((e as Error).message); }
    expect(message).toContain('only available on Chromium');
    return;
  }
  const session = await page.context().newCDPSession(page);
  const { result } = await session.send('Runtime.evaluate', { expression: '1 + 1' });
  expect(result.value).toBe(2);
});

test('CDP events reach on, once and off listeners', async ({ page, browserName }) => {
  if (browserName !== 'chromium') return;
  await page.goto('/plain');
  const session = await page.context().newCDPSession(page);
  await session.send('Network.enable');
  await session.send('Page.enable');

  // Events a command produces are delivered before the command resolves.
  const urls: string[] = [];
  const onRequest = (e: any) => urls.push(e.request.url);
  session.on('Network.requestWillBeSent', onRequest);
  let loads = 0;
  session.once('Page.loadEventFired', () => { loads++; });
  await page.goto('/plain?n=1');
  expect(urls.some((u) => u.endsWith('/plain?n=1'))).toBe(true);
  await page.goto('/plain?n=2');
  expect(urls.some((u) => u.endsWith('/plain?n=2'))).toBe(true);
  expect(loads).toBe(1);

  // Events the page produces on its own reach listeners without any command.
  const pinged = new Promise<void>((resolve) => {
    let pingId = '';
    session.on('Network.requestWillBeSent', (e: any) => {
      if (e.request.url.endsWith('/ping')) pingId = e.requestId;
    });
    session.on('Network.loadingFinished', (e: any) => {
      if (pingId && e.requestId === pingId) resolve();
    });
  });
  await page.evaluate(() => { setTimeout(() => fetch('/ping'), 100); });
  await pinged;

  // A removed listener hears nothing more.
  session.off('Network.requestWillBeSent', onRequest);
  const before = urls.length;
  await page.goto('/plain?n=3');
  expect(urls.length).toBe(before);
});

test('send reports protocol errors', async ({ page, browserName }) => {
  if (browserName !== 'chromium') return;
  await page.goto('/plain');
  const session = await page.context().newCDPSession(page);
  let message = '';
  try { await session.send('Nope.notAMethod'); } catch (e) { message = String((e as Error).message); }
  expect(message).toContain('Nope.notAMethod');
  // The session is still usable after a failed call.
  const { result } = await session.send('Runtime.evaluate', { expression: 'document.title' });
  expect(result.value).toBe('plain');
});

test('detach ends the session and leaves the page working', async ({ page, browserName }) => {
  if (browserName !== 'chromium') return;
  await page.goto('/plain');
  const session = await page.context().newCDPSession(page);
  await session.send('Runtime.enable');
  await session.detach();
  let message = '';
  try { await session.send('Runtime.evaluate', { expression: '1' }); } catch (e) { message = String((e as Error).message); }
  expect(message).toMatch(/detached|closed/i);
  // A second session works, and so does the page itself.
  const other = await page.context().newCDPSession(page);
  const { result } = await other.send('Runtime.evaluate', { expression: '40 + 2' });
  expect(result.value).toBe(42);
  await expect(page).toHaveTitle('plain');
});

test.describe.serial('override isolation', () => {
  test('an override left attached by one test', async ({ page, browserName }) => {
    if (browserName !== 'chromium') return;
    await page.goto('/plain');
    const session = await page.context().newCDPSession(page);
    await session.send('Emulation.setUserAgentOverride', { userAgent: 'cdp-leak' });
    expect(await page.evaluate(() => navigator.userAgent)).toBe('cdp-leak');
  });

  test('does not reach the next test', async ({ page, browserName }) => {
    if (browserName !== 'chromium') return;
    await page.goto('/plain');
    expect(await page.evaluate(() => navigator.userAgent)).not.toBe('cdp-leak');
  });
});
"#;

#[test]
fn test_v036_new_cdp_session() {
    let base = start_server();
    let env = new_env("cdp", &base);
    env.write("tests/cdp.spec.ts", CDP_SPEC);
    let report = env.test_json(&["tests/cdp.spec.ts"]);
    assert_all_passed(
        &report,
        &[
            "context.newCDPSession",
            "CDP events reach on, once and off listeners",
            "send reports protocol errors",
            "detach ends the session and leaves the page working",
            "an override left attached by one test",
            "does not reach the next test",
        ],
    );
}
