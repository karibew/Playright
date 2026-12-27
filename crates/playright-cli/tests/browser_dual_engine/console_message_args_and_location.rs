//! Acceptance tests for GitHub issue #47 (`ConsoleMessage.args()` and
//! `ConsoleMessage.location()`) across Chromium and WebKit.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use crate::common::{assert_passed_on_all_engines, respond, start_http_server, RunnerEnv};

const PAGE: &str = r##"<!doctype html>
<html>
<head>
  <meta charset="utf-8">
  <title>Console Args & Location</title>
</head>
<body>
  <h1 id="heading">Console Test</h1>
  <script src="/app.js"></script>
</body>
</html>"##;

const APP_JS: &str = "// line 0\n\
function emitPrimitives() {\n\
  console.log('hello', 42, true, null, undefined);\n\
}\n\
function emitObjects() {\n\
  console.warn('payload', { a: 1, nested: { items: [2, 3] } }, [10, 'x']);\n\
}\n\
function emitErrorWithFn() {\n\
  console.error('fn-arg', function sampleFn() { return 1; });\n\
}\n\
window.emitPrimitives = emitPrimitives;\n\
window.emitObjects = emitObjects;\n\
window.emitErrorWithFn = emitErrorWithFn;\n";

fn start_server() -> String {
    start_http_server(|socket, req| match req.path.as_str() {
        "/" => respond(socket, "200 OK", "text/html; charset=utf-8", PAGE),
        "/app.js" => respond(
            socket,
            "200 OK",
            "application/javascript; charset=utf-8",
            APP_JS,
        ),
        "/favicon.ico" => respond(socket, "204 No Content", "image/x-icon", ""),
        _ => respond(socket, "404 Not Found", "text/plain", "not found"),
    })
}

fn new_env(name: &str, base: &str) -> RunnerEnv {
    RunnerEnv::with_engines("pr-console", name, Some(base)).with_max_hot_tabs("4")
}

const CONSOLE_ARGS_LOCATION_SPEC: &str = r#"
import { test, expect } from '@crewkit/playright';
import type { ConsoleMessage } from '@crewkit/playright';

test('console message exposes primitive and object args and source location', async ({ page }) => {
  await page.goto('/');

  const received: ConsoleMessage[] = [];
  page.on('console', (msg) => {
    received.push(msg);
  });

  await page.evaluate(() => {
    (window as unknown as { emitPrimitives(): void }).emitPrimitives();
  });

  await expect.poll(() => received.length, { timeout: 3000 }).toBeGreaterThanOrEqual(1);
  const primMsg = received[0];
  expect(primMsg.type()).toBe('log');
  expect(primMsg.text()).toContain('hello');
  expect(primMsg.page() === page).toBe(true);

  const primArgs = primMsg.args();
  expect(primArgs.length).toBe(5);
  expect(await primArgs[0].jsonValue()).toBe('hello');
  expect(await primArgs[1].jsonValue()).toBe(42);
  expect(await primArgs[2].jsonValue()).toBe(true);
  expect(await primArgs[3].jsonValue()).toBeNull();
  expect(await primArgs[4].jsonValue()).toBeUndefined();
  expect(primArgs[0].toString()).toContain('hello');
  expect(await primArgs[1].evaluate((n: unknown) => (n as number) * 2)).toBe(84);

  const primLoc = primMsg.location();
  expect(primLoc.url).toContain('/app.js');
  expect(primLoc.lineNumber).toBe(2);
  expect(primLoc.columnNumber).toBeGreaterThanOrEqual(0);

  // Dispose handle and verify subsequent jsonValue throws
  await primArgs[0].dispose();
  let disposedThrew = false;
  try {
    await primArgs[0].jsonValue();
  } catch (err) {
    disposedThrew = /disposed/i.test(String(err));
  }
  expect(disposedThrew).toBe(true);

  await page.evaluate(() => {
    (window as unknown as { emitObjects(): void }).emitObjects();
  });

  await expect.poll(() => received.length, { timeout: 3000 }).toBeGreaterThanOrEqual(2);
  const objMsg = received[1];
  expect(objMsg.type()).toBe('warning');
  expect(objMsg.text()).toContain('payload');

  const objArgs = objMsg.args();
  expect(objArgs.length).toBe(3);
  expect(await objArgs[0].jsonValue()).toBe('payload');
  expect(await objArgs[1].jsonValue()).toEqual({ a: 1, nested: { items: [2, 3] } });
  expect(await objArgs[2].jsonValue()).toEqual([10, 'x']);

  const objLoc = objMsg.location();
  expect(objLoc.url).toContain('/app.js');
  expect(objLoc.lineNumber).toBe(5);

  await page.evaluate(() => {
    (window as unknown as { emitErrorWithFn(): void }).emitErrorWithFn();
  });

  await expect.poll(() => received.length, { timeout: 3000 }).toBeGreaterThanOrEqual(3);
  const errMsg = received[2];
  expect(errMsg.type()).toBe('error');
  const errArgs = errMsg.args();
  expect(errArgs.length).toBe(2);
  expect(await errArgs[0].jsonValue()).toBe('fn-arg');
  expect(errArgs[1].toString().length).toBeGreaterThan(0);
  const errLoc = errMsg.location();
  expect(errLoc.url).toContain('/app.js');
  expect(errLoc.lineNumber).toBe(8);
});
"#;

#[test]
fn test_console_message_args_and_location() {
    let base = start_server();
    let env = new_env("47", &base);
    env.write("tests/console-args-location.spec.ts", CONSOLE_ARGS_LOCATION_SPEC);
    let report = env.test_json(&["tests/console-args-location.spec.ts"]);
    assert_passed_on_all_engines(
        &report,
        &["console message exposes primitive and object args and source location"],
    );
}
