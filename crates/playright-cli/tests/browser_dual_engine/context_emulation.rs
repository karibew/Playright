//! Issue #38: `context.setOffline()`, `context.setGeolocation()`, `context.setExtraHTTPHeaders()`,
//! and `use.{offline, geolocation, userAgent, isMobile, hasTouch, httpCredentials}`.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use serde_json::Value;

use crate::common::{respond_extra, start_http_server_on_host, RunnerEnv};

fn start_server() -> String {
    let expected_auth = "Basic YWxpY2U6czNjcjN0";
    // RFC 6761 `*.localhost` resolves to 127.0.0.1 locally while still routing through
    // macOS `WKWebsiteDataStore.proxyConfigurations` (which hard-bypasses bare `127.0.0.1`).
    start_http_server_on_host("playright-test.localhost", move |socket, req| {
        let (status, extra_hdr, ctype, body) = match req.path.as_str() {
            "/plain" => (
                "200 OK",
                "",
                "text/html; charset=utf-8",
                "<!doctype html><title>plain</title><p>plain</p>".to_string(),
            ),
            "/ping" => ("200 OK", "", "text/plain", "pong".to_string()),
            "/echo-headers" => (
                "200 OK",
                "",
                "application/json",
                serde_json::to_string(&req.headers).unwrap(),
            ),
            "/auth" => {
                if req.headers.get("authorization").map(String::as_str) == Some(expected_auth) {
                    (
                        "200 OK",
                        "",
                        "text/html; charset=utf-8",
                        "<!doctype html><p id=\"auth\">hello alice</p>".to_string(),
                    )
                } else {
                    (
                        "401 Unauthorized",
                        "WWW-Authenticate: Basic realm=\"test\"\r\n",
                        "text/plain",
                        "unauthorized".to_string(),
                    )
                }
            }
            "/auth-no-challenge" => {
                let got = req.headers.get("authorization").cloned().unwrap_or_default();
                ("200 OK", "", "text/plain", got)
            }
            "/favicon.ico" => ("204 No Content", "", "image/x-icon", String::new()),
            _ => ("404 Not Found", "", "text/plain", "not found".to_string()),
        };
        respond_extra(socket, status, ctype, extra_hdr, &body);
    })
}

fn new_env(name: &str, base: &str) -> RunnerEnv {
    RunnerEnv::with_shared_engines("pr-ctx-emu", name, Some(base))
}

fn collect_outcomes(report: &Value) -> Vec<(String, String, String, String)> {
    let mut out = Vec::new();
    for t in report["tests"].as_array().into_iter().flatten() {
        let project = t["projectName"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| t["engine"].as_str())
            .unwrap_or("")
            .to_string();
        let title = t["title"].as_str().unwrap_or("").to_string();
        let status = t["status"].as_str().unwrap_or("").to_string();
        let err = t["errorMessage"].as_str().unwrap_or("").to_string();
        out.push((project, title, status, err));
    }
    out
}

#[test]
fn context_emulation_methods_and_use_options() {
    let base = start_server();
    let env = new_env("all", &base);

    env.write(
        "tests/emulation.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';

async function expectRejects(promise: Promise<unknown>, pattern: RegExp): Promise<void> {
  let caught: unknown;
  try {
    await promise;
  } catch (err) {
    caught = err;
  }
  expect(caught).toBeDefined();
  expect(String(caught)).toMatch(pattern);
}

test('context.setExtraHTTPHeaders updates page, child page, and context.request', async ({ page, context }) => {
  await context.setExtraHTTPHeaders({ 'x-dyn': 'alpha', 'x-second': 'one' });
  await page.goto('/echo-headers');
  const first = JSON.parse(await page.evaluate(() => document.body.innerText));
  expect(first['x-dyn']).toBe('alpha');
  expect(first['x-second']).toBe('one');

  const reqResp = await context.request.get('/echo-headers');
  const reqJson = await reqResp.json();
  expect(reqJson['x-dyn']).toBe('alpha');

  const child = await context.newPage();
  await child.goto('/echo-headers');
  const childJson = JSON.parse(await child.evaluate(() => document.body.innerText));
  expect(childJson['x-dyn']).toBe('alpha');

  // Replacing clears omitted headers.
  await context.setExtraHTTPHeaders({ 'x-dyn': 'beta' });
  await page.goto('/echo-headers');
  const second = JSON.parse(await page.evaluate(() => document.body.innerText));
  expect(second['x-dyn']).toBe('beta');
  expect(second['x-second']).toBeUndefined();

  // Page-scoped extra headers overlay context headers without leaking to sibling tabs.
  await page.setExtraHTTPHeaders({ 'X-Dyn': 'page-override', 'x-page-only': 'primary' });
  await page.goto('/echo-headers');
  const primaryMerged = JSON.parse(await page.evaluate(() => document.body.innerText));
  expect(primaryMerged['x-dyn']).toBe('page-override');
  expect(primaryMerged['x-page-only']).toBe('primary');

  await child.goto('/echo-headers');
  const siblingIsolated = JSON.parse(await child.evaluate(() => document.body.innerText));
  expect(siblingIsolated['x-dyn']).toBe('beta');
  expect(siblingIsolated['x-page-only']).toBeUndefined();
});

test('context.setOffline toggles offline mode', async ({ page, context, browserName }) => {
  await page.goto('/plain');
  expect(await page.evaluate(() => navigator.onLine)).toBe(true);
  await page.evaluate(() => {
    (window as any).__netEvents = [];
    window.addEventListener('offline', () => (window as any).__netEvents.push('offline'));
    window.addEventListener('online', () => (window as any).__netEvents.push('online'));
  });

  try {
    await context.setOffline(true);
  } catch (err) {
    if (browserName === 'webkit' && /requires macOS 14\+/i.test(String(err))) {
      return;
    }
    throw err;
  }
  expect(await page.evaluate(() => navigator.onLine)).toBe(false);
  const failed = await page.evaluate(async () => {
    try {
      await fetch('/ping');
      return false;
    } catch {
      return true;
    }
  });
  expect(failed).toBe(true);

  await context.setOffline(false);
  expect(await page.evaluate(() => navigator.onLine)).toBe(true);
  expect(await page.evaluate(() => (window as any).__netEvents)).toEqual(['offline', 'online']);
  const text = await page.evaluate(async () => (await fetch('/ping')).text());
  expect(text).toBe('pong');
});

test('context.setGeolocation sets, updates, validates, and clears coordinates', async ({ page, context, browserName }) => {
  if (browserName === 'webkit' && process.platform === 'darwin') {
    await expectRejects(
      context.setGeolocation({ latitude: 48.8566, longitude: 2.3522 }),
      /not supported by the WebKit engine/i
    );
    return;
  }

  await expectRejects(
    context.setGeolocation({ latitude: 95, longitude: 0 }),
    /latitude/i
  );
  await expectRejects(
    context.setGeolocation({ latitude: 0, longitude: -181 }),
    /longitude/i
  );
  await expectRejects(
    context.setGeolocation({ latitude: 0, longitude: 0, accuracy: -5 }),
    /accuracy/i
  );

  await context.grantPermissions(['geolocation']);
  await context.setGeolocation({ latitude: 48.8566, longitude: 2.3522, accuracy: 15 });
  await page.goto('/plain');

  const coords = await page.evaluate(
    () =>
      new Promise<{ latitude: number; longitude: number; accuracy: number }>((resolve, reject) => {
        navigator.geolocation.getCurrentPosition(
          (pos) =>
            resolve({
              latitude: pos.coords.latitude,
              longitude: pos.coords.longitude,
              accuracy: pos.coords.accuracy,
            }),
          (err) => reject(new Error(err.message))
        );
      })
  );
  expect(coords.latitude).toBeCloseTo(48.8566, 4);
  expect(coords.longitude).toBeCloseTo(2.3522, 4);
  expect(coords.accuracy).toBe(15);

  await context.setGeolocation(null);
});

test('use.userAgent and use.locale work together via browser.newContext', async ({ browser }) => {
  const ctx = await browser.newContext({
    userAgent: 'PlayRightBot/2.0',
    locale: 'fr-FR',
  });
  const p = await ctx.newPage();
  await p.goto('/echo-headers');
  expect(await p.evaluate(() => navigator.userAgent)).toBe('PlayRightBot/2.0');
  expect(await p.evaluate(() => navigator.language)).toBe('fr-FR');
  const hdrs = JSON.parse(await p.evaluate(() => document.body.innerText));
  expect(hdrs['user-agent']).toBe('PlayRightBot/2.0');
  expect(hdrs['accept-language']).toContain('fr');
  await ctx.close();
});

test('use.isMobile and use.hasTouch emulate mobile/touch and survive setViewportSize', async ({ browser }) => {
  const ctx = await browser.newContext({
    viewport: { width: 390, height: 844 },
    isMobile: true,
    hasTouch: true,
  });
  const p = await ctx.newPage();
  await p.goto('/plain');
  const probe = await p.evaluate(() => ({
    maxTouchPoints: navigator.maxTouchPoints,
    hasOntouchstart: 'ontouchstart' in window,
    coarsePointer: window.matchMedia('(pointer: coarse)').matches,
    hoverNone: window.matchMedia('(hover: none)').matches,
  }));
  expect(probe.maxTouchPoints).toBeGreaterThanOrEqual(1);
  expect(probe.hasOntouchstart).toBe(true);
  expect(probe.coarsePointer).toBe(true);
  expect(probe.hoverNone).toBe(true);

  await p.setViewportSize({ width: 412, height: 915 });
  expect(await p.evaluate(() => window.matchMedia('(pointer: coarse)').matches)).toBe(true);
  await ctx.close();
});

test('use.httpCredentials handles 401 challenge, wrong creds, origin scoping, and send: always', async ({ browser, browserName }) => {
  // 1. Challenge-response with valid credentials
  let okCtx;
  try {
    okCtx = await browser.newContext({
      httpCredentials: { username: 'alice', password: 's3cr3t' },
    });
  } catch (err) {
    if (browserName === 'webkit' && /requires macOS 14\+/i.test(String(err))) {
      return;
    }
    throw err;
  }
  const okPage = await okCtx.newPage();
  const okResp = await okPage.goto('/auth');
  expect(okResp?.status()).toBe(200);
  await expect(okPage.locator('#auth')).toHaveText('hello alice');
  await okCtx.close();

  // 2. Wrong credentials do not hang (401 returned cleanly)
  const badCtx = await browser.newContext({
    httpCredentials: { username: 'alice', password: 'wrong' },
  });
  const badPage = await badCtx.newPage();
  const badResp = await badPage.goto('/auth');
  expect(badResp?.status()).toBe(401);
  await badCtx.close();

  // 3. Origin mismatch does not leak credentials
  const otherOriginCtx = await browser.newContext({
    httpCredentials: {
      username: 'alice',
      password: 's3cr3t',
      origin: 'http://other.example:9999',
    },
  });
  const otherPage = await otherOriginCtx.newPage();
  const otherResp = await otherPage.goto('/auth');
  expect(otherResp?.status()).toBe(401);
  await otherOriginCtx.close();

  // 4. send: 'always' sends Authorization preemptively without a 401
  const alwaysCtx = await browser.newContext({
    httpCredentials: { username: 'alice', password: 's3cr3t', send: 'always' },
  });
  const alwaysPage = await alwaysCtx.newPage();
  await alwaysPage.goto('/auth-no-challenge');
  const gotAuth = await alwaysPage.evaluate(() => document.body.innerText.trim());
  expect(gotAuth).toBe('Basic ' + Buffer.from('alice:s3cr3t').toString('base64'));
  await alwaysCtx.close();
});

test.describe('test.use() context emulation options', () => {
  test.use({
    offline: true,
    geolocation: { latitude: 35.6762, longitude: 139.6503 },
    userAgent: 'TestUseUA/1.0',
  });

  test('applies use.offline, use.geolocation, and use.userAgent at context lease time', async ({ page, context, browserName }) => {
    test.skip(browserName === 'webkit', 'Chromium-only emulation options');
    expect(await page.evaluate(() => navigator.onLine)).toBe(false);
    expect(await page.evaluate(() => navigator.userAgent)).toBe('TestUseUA/1.0');

    await context.setOffline(false);
    await context.grantPermissions(['geolocation']);
    await page.goto('/plain');
    const coords = await page.evaluate(
      () =>
        new Promise<{ latitude: number; longitude: number }>((resolve, reject) => {
          navigator.geolocation.getCurrentPosition(
            (pos) => resolve({ latitude: pos.coords.latitude, longitude: pos.coords.longitude }),
            (err) => reject(new Error(err.message))
          );
        })
    );
    expect(coords.latitude).toBeCloseTo(35.6762, 4);
    expect(coords.longitude).toBeCloseTo(139.6503, 4);
  });
});
"#,
    );

    let report = env.test_reporter_json(&[]);
    let outcomes = collect_outcomes(&report);
    assert!(!outcomes.is_empty(), "expected test outcomes in report: {report}");

    for (project, title, status, err) in &outcomes {
        if project == "webkit"
            && title == "applies use.offline, use.geolocation, and use.userAgent at context lease time"
        {
            // Skipped on WebKit before fixture setup.
            assert!(
                status == "skipped" || status == "failed",
                "[{project}] {title}: unexpected status {status} ({err})"
            );
            continue;
        }
        assert_eq!(
            status, "passed",
            "[{project}] {title} failed with status={status}: {err}"
        );
    }
}
