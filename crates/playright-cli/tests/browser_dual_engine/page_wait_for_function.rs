//! `page.waitForFunction(fn, arg?, { polling?, timeout? })` (issue #34):
//! Dual-engine (Chromium + WebKit) E2E coverage for polling modes, JSHandle return values,
//! arguments, string expressions, async predicates, DOM/unserializable return values,
//! error propagation, timeout behavior, concurrent actions, and navigation survival.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use crate::common::{
    assert_passed_on_all_engines_exact as assert_all_passed, respond, start_http_server, RunnerEnv,
};

fn start_server() -> String {
    start_http_server(|socket, req| {
        let (status, ctype, body) = match req.path.as_str() {
            "/start" => (
                "200 OK",
                "text/html; charset=utf-8",
                "<!doctype html><html><head><title>Start</title></head><body>\
                 <button id='inc' onclick='window.__clicks = (window.__clicks || 0) + 1'>Inc</button>\
                 <a id='go-second' href='/second'>Go Second</a>\
                 <script>\
                   window.__stage = 'start';\
                   window.__ready = false;\
                   window.__count = 0;\
                   window.__payload = null;\
                   setTimeout(() => { window.__ready = true; window.__count = 5; window.__payload = { ok: true, count: 5 }; }, 120);\
                   setTimeout(() => { const d = document.createElement('div'); d.id = 'late-el'; d.textContent = 'arrived'; document.body.appendChild(d); }, 120);\
                 </script>\
                 </body></html>",
            ),
            "/redirect" => (
                "200 OK",
                "text/html; charset=utf-8",
                "<!doctype html><html><head><title>Redirecting</title></head><body>\
                 <script>\
                   window.__stage = 'redirect';\
                   setTimeout(() => { window.location.href = '/second'; }, 100);\
                 </script>\
                 </body></html>",
            ),
            "/second" => (
                "200 OK",
                "text/html; charset=utf-8",
                "<!doctype html><html><head><title>Second</title></head><body>\
                 <h1>Second Page</h1>\
                 <script>\
                   window.__stage = 'loading';\
                   setTimeout(() => { window.__stage = 'second-ready'; }, 80);\
                 </script>\
                 </body></html>",
            ),
            "/favicon.ico" => ("204 No Content", "image/x-icon", ""),
            _ => ("404 Not Found", "text/plain", "not found"),
        };
        respond(socket, status, ctype, body);
    })
}

fn new_env(name: &str, base: &str) -> RunnerEnv {
    RunnerEnv::with_shared_engines("pr-waitfn", name, Some(base))
}

const WAIT_FN_SPEC: &str = r#"import { test, expect } from '@crewkit/playright';

test('waitForFunction resolves immediate, delayed, arg, string, and async predicates with JSHandle', async ({ page }) => {
  await page.goto('/start');

  // Immediate truthy primitive
  const imm = await page.waitForFunction(() => 42);
  expect(await imm.jsonValue()).toBe(42);
  expect(imm.asElement()).toBeNull();
  expect(await imm.evaluate((v, add) => v + add, 8)).toBe(50);
  await imm.dispose();
  let disposedErr = '';
  try {
    await imm.jsonValue();
  } catch (e) {
    disposedErr = String((e as Error).message);
  }
  expect(disposedErr).toContain('disposed');

  // Delayed object payload + getProperty / getProperties
  const objHandle = await page.waitForFunction(() => (window as any).__payload);
  expect(await objHandle.jsonValue()).toEqual({ ok: true, count: 5 });
  const countProp = await objHandle.getProperty('count');
  expect(await countProp.jsonValue()).toBe(5);
  const props = await objHandle.getProperties();
  expect(await props.get('ok')?.jsonValue()).toBe(true);

  // Argument passing
  const withArg = await page.waitForFunction(
    ({ min, label }) => ((window as any).__count >= min ? `${label}:${(window as any).__count}` : false),
    { min: 5, label: 'hits' }
  );
  expect(await withArg.jsonValue()).toBe('hits:5');

  // String expression (with and without arg)
  const strNoArg = await page.waitForFunction('window.__ready === true');
  expect(await strNoArg.jsonValue()).toBe(true);
  const strWithArg = await page.waitForFunction('(n) => window.__count === n', 5);
  expect(await strWithArg.jsonValue()).toBe(true);

  // Async predicate
  const asyncRes = await page.waitForFunction(async () => {
    await new Promise((r) => setTimeout(r, 15));
    return (window as any).__ready ? 'async-ok' : null;
  });
  expect(await asyncRes.jsonValue()).toBe('async-ok');
});

test('waitForFunction handles DOM elements and unserializable truthy values', async ({ page }) => {
  await page.goto('/start');

  // DOM Element return value (very common in Playwright tests)
  const elHandle = await page.waitForFunction(() => document.querySelector('#late-el'));
  expect(elHandle).toBeTruthy();

  // Circular / unserializable truthy value (window) resolves without crashing
  const winHandle = await page.waitForFunction(() => window);
  let serErr = '';
  try {
    await winHandle.jsonValue();
  } catch (e) {
    serErr = String((e as Error).message);
  }
  expect(serErr).toContain('not JSON-serializable');
});

test('waitForFunction supports raf vs numeric polling and validates polling option', async ({ page }) => {
  await page.goto('/start');

  // Numeric polling interval (120ms) should run far fewer times than raf over ~350ms
  await page.evaluate(() => {
    (window as any).__pollCount = 0;
    (window as any).__doneNumeric = false;
    setTimeout(() => { (window as any).__doneNumeric = true; }, 320);
  });
  await page.waitForFunction(
    () => {
      (window as any).__pollCount += 1;
      return (window as any).__doneNumeric;
    },
    undefined,
    { polling: 120, timeout: 2000 }
  );
  const numericPolls = await page.evaluate(() => (window as any).__pollCount as number);
  expect(numericPolls).toBeGreaterThanOrEqual(2);
  expect(numericPolls).toBeLessThanOrEqual(6);

  // Explicit raf polling
  await page.evaluate(() => {
    (window as any).__rafDone = false;
    setTimeout(() => { (window as any).__rafDone = true; }, 80);
  });
  const rafHandle = await page.waitForFunction(() => (window as any).__rafDone, undefined, { polling: 'raf' });
  expect(await rafHandle.jsonValue()).toBe(true);

  // Invalid polling values reject immediately
  let nonPosErr = '';
  try {
    await page.waitForFunction(() => true, undefined, { polling: 0 });
  } catch (e) {
    nonPosErr = String((e as Error).message);
  }
  expect(nonPosErr).toContain('non-positive');

  let unknownErr = '';
  try {
    await page.waitForFunction(() => true, undefined, { polling: 'mutation' as any });
  } catch (e) {
    unknownErr = String((e as Error).message);
  }
  expect(unknownErr).toContain('Unknown polling option');
});

test('waitForFunction enforces timeout and propagates predicate exceptions immediately', async ({ page }) => {
  await page.goto('/start');

  // Timeout on persistently falsy predicate
  const t0 = Date.now();
  let timeoutErr = '';
  try {
    await page.waitForFunction(() => false, undefined, { timeout: 220 });
  } catch (e) {
    timeoutErr = String((e as Error).message);
  }
  const elapsed = Date.now() - t0;
  expect(timeoutErr).toContain('waitForFunction');
  expect(timeoutErr).toContain('220ms');
  expect(elapsed).toBeGreaterThanOrEqual(180);
  expect(elapsed).toBeLessThan(1500);

  // Timeout on hanging async predicate
  let hangErr = '';
  try {
    await page.waitForFunction(() => new Promise(() => {}), undefined, { timeout: 200 });
  } catch (e) {
    hangErr = String((e as Error).message);
  }
  expect(hangErr).toContain('200ms');

  // Sync exception rejects immediately (does not wait for timeout)
  const tErr = Date.now();
  let syncErr = '';
  try {
    await page.waitForFunction(() => {
      throw new Error('predicate-sync-boom');
    }, undefined, { timeout: 5000 });
  } catch (e) {
    syncErr = String((e as Error).message);
  }
  expect(syncErr).toContain('predicate-sync-boom');
  expect(Date.now() - tErr).toBeLessThan(2000);

  // Async rejection rejects immediately
  let asyncErr = '';
  try {
    await page.waitForFunction(async () => {
      throw new Error('predicate-async-boom');
    }, undefined, { timeout: 5000 });
  } catch (e) {
    asyncErr = String((e as Error).message);
  }
  expect(asyncErr).toContain('predicate-async-boom');
});

test('waitForFunction survives navigation and interleaves with concurrent actions', async ({ page }) => {
  // 1. Concurrent Promise.all with click does not deadlock
  await page.goto('/start');
  const [clickHandle] = await Promise.all([
    page.waitForFunction(() => ((window as any).__clicks ?? 0) >= 1, undefined, { timeout: 3000 }),
    page.locator('#inc').click(),
  ]);
  expect(await clickHandle.jsonValue()).toBe(true);

  // 2. Survives client-initiated full navigation
  await page.goto('/redirect');
  const navHandle = await page.waitForFunction(
    () => ((window as any).__stage === 'second-ready' ? (window as any).__stage : false),
    undefined,
    { timeout: 5000 }
  );
  expect(await navHandle.jsonValue()).toBe('second-ready');

  // 3. Survives link-click navigation in Promise.all
  await page.goto('/start');
  const [linkNavHandle] = await Promise.all([
    page.waitForFunction(
      () => ((window as any).__stage === 'second-ready' ? document.title : false),
      undefined,
      { timeout: 5000 }
    ),
    page.locator('#go-second').click(),
  ]);
  expect(await linkNavHandle.jsonValue()).toBe('Second');
});
"#;

#[test]
fn page_wait_for_function_end_to_end() {
    let base = start_server();
    let env = new_env("e2e", &base);
    env.write("tests/wait_for_function.spec.ts", WAIT_FN_SPEC);

    let report = env.test_json(&["tests/wait_for_function.spec.ts"]);
    assert_all_passed(
        &report,
        &[
            "waitForFunction resolves immediate, delayed, arg, string, and async predicates with JSHandle",
            "waitForFunction handles DOM elements and unserializable truthy values",
            "waitForFunction supports raf vs numeric polling and validates polling option",
            "waitForFunction enforces timeout and propagates predicate exceptions immediately",
            "waitForFunction survives navigation and interleaves with concurrent actions",
        ],
    );
}
