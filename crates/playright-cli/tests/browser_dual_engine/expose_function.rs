//! `page.exposeFunction()` / `page.exposeBinding()` and `context.exposeFunction()` /
//! `context.exposeBinding()` (issue #36): dual-engine E2E tests covering Chromium and (on macOS)
//! WebKit.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use crate::common::{
    assert_all_passed_min as assert_all_passed, respond_bytes, start_http_server, RunnerEnv,
    PROJECTS,
};

fn start_server() -> String {
    start_http_server(|socket, req| {
        let (status, ctype, body): (&str, &str, &[u8]) = match req.path.as_str() {
            "/page1" => (
                "200 OK",
                "text/html; charset=utf-8",
                b"<!doctype html><html><head><title>Page 1</title></head><body><h1>Page 1</h1></body></html>",
            ),
            "/page2" => (
                "200 OK",
                "text/html; charset=utf-8",
                b"<!doctype html><html><head><title>Page 2</title></head><body><h1>Page 2</h1></body></html>",
            ),
            "/with-iframe" => (
                "200 OK",
                "text/html; charset=utf-8",
                b"<!doctype html><html><head><title>Parent</title></head><body><iframe name=\"child-frame\" src=\"/child\"></iframe></body></html>",
            ),
            "/child" => (
                "200 OK",
                "text/html; charset=utf-8",
                b"<!doctype html><html><head><title>Child</title></head><body><p>Child</p></body></html>",
            ),
            "/favicon.ico" => ("204 No Content", "image/x-icon", b""),
            _ => ("404 Not Found", "text/plain", b"not found"),
        };
        respond_bytes(socket, status, ctype, "Cache-Control: no-store\r\n", body);
    })
}

fn new_env(name: &str, base: &str) -> RunnerEnv {
    RunnerEnv::with_shared_engines("pr-expose-fn", name, Some(base))
}

#[test]
fn expose_function_and_binding_dual_engine_e2e() {
    let base = start_server();
    let env = new_env("e2e", &base);

    env.write(
        "tests/expose_function.spec.ts",
        r#"
import { test, expect } from '@crewkit/playright';

test('page.exposeFunction: sync, async, serialization, undefined, navigation, concurrency', async ({ page }) => {
  await page.goto('/page1');

  await page.exposeFunction('add', (a: number, b: number) => a + b);
  await page.exposeFunction('asyncEcho', async (obj: { x: number; y: string }, undef: unknown) => {
    await new Promise((r) => setTimeout(r, 15));
    return { x: obj.x * 2, y: obj.y.toUpperCase(), undefIsUndefined: undef === undefined };
  });
  await page.exposeFunction('voidFn', () => undefined);

  // Immediately available on already-loaded page.
  const sum = await page.evaluate(() => (window as any).add(19, 23));
  expect(sum).toBe(42);

  const echoed = await page.evaluate(() => (window as any).asyncEcho({ x: 7, y: 'ok' }, undefined));
  expect(echoed).toEqual({ x: 14, y: 'OK', undefIsUndefined: true });

  const undefResult = await page.evaluate(async () => {
    const res = await (window as any).voidFn();
    return res === undefined;
  });
  expect(undefResult).toBe(true);

  // Concurrent calls resolve independently.
  const concurrent = await page.evaluate(() =>
    Promise.all([(window as any).add(1, 2), (window as any).add(10, 20), (window as any).add(100, 200)])
  );
  expect(concurrent).toEqual([3, 30, 300]);

  // Survives navigation and reload.
  await page.goto('/page2');
  expect(await page.evaluate(() => (window as any).add(5, 6))).toBe(11);
  await page.reload();
  expect(await page.evaluate(() => (window as any).add(8, 9))).toBe(17);
});

test('page.exposeFunction: error propagation rejects page Promise', async ({ page }) => {
  await page.goto('/page1');
  await page.exposeFunction('boom', () => {
    throw new Error('kaboom from node');
  });
  await page.exposeFunction('asyncBoom', async () => {
    throw new Error('async kaboom');
  });

  const syncErr = await page.evaluate(async () => {
    try {
      await (window as any).boom();
      return null;
    } catch (e: any) {
      return e.message;
    }
  });
  expect(syncErr).toContain('kaboom from node');

  const asyncErr = await page.evaluate(async () => {
    try {
      await (window as any).asyncBoom();
      return null;
    } catch (e: any) {
      return e.message;
    }
  });
  expect(asyncErr).toContain('async kaboom');
});

test('page.exposeBinding: source metadata and handle option', async ({ page, context }) => {
  await page.goto('/page1');

  let seenSourceOk = false;
  await page.exposeBinding('inspectBinding', (source, label: string) => {
    seenSourceOk =
      source.page === page &&
      source.context === context &&
      source.frame === page.mainFrame();
    return `${label}:${source.page.url().endsWith('/page1')}`;
  });

  const out = await page.evaluate(() => (window as any).inspectBinding('hello'));
  expect(out).toBe('hello:true');
  expect(seenSourceOk).toBe(true);

  // { handle: true } passes a JSHandle for the single argument.
  await page.exposeBinding(
    'withHandle',
    async (source, handle) => {
      const val = await handle.jsonValue();
      const prop = await handle.getProperty('n');
      const n = await prop.jsonValue();
      await handle.dispose();
      return { ok: source.page === page, val, n };
    },
    { handle: true }
  );

  const handleOut = await page.evaluate(() => (window as any).withHandle({ n: 99, s: 'hi' }));
  expect(handleOut).toEqual({ ok: true, val: { n: 99, s: 'hi' }, n: 99 });
});

test('duplicate registration throws on page and context', async ({ page, context }) => {
  await page.goto('/page1');
  await page.exposeFunction('dupPage', () => 1);
  let err1 = '';
  try {
    await page.exposeFunction('dupPage', () => 2);
  } catch (e: any) {
    err1 = e.message;
  }
  expect(err1).toContain('already registered');

  let err2 = '';
  try {
    await context.exposeFunction('dupPage', () => 3);
  } catch (e: any) {
    err2 = e.message;
  }
  expect(err2).toContain('already registered');

  await context.exposeFunction('dupCtx', () => 10);
  let err3 = '';
  try {
    await context.exposeFunction('dupCtx', () => 20);
  } catch (e: any) {
    err3 = e.message;
  }
  expect(err3).toContain('already registered');

  let err4 = '';
  try {
    await page.exposeFunction('dupCtx', () => 30);
  } catch (e: any) {
    err4 = e.message;
  }
  expect(err4).toContain('already registered');
});

test('context.exposeFunction and context.exposeBinding apply across existing and new pages', async ({ page, context }) => {
  await page.goto('/page1');
  await page.exposeFunction('pageOnly', () => 'p1');

  const seenPages: string[] = [];
  await context.exposeBinding('ctxTag', (source, v: string) => {
    seenPages.push(source.page.url());
    return `${v}:${source.context === context}`;
  });
  await context.exposeFunction('ctxMul', (a: number, b: number) => a * b);

  expect(await page.evaluate(() => (window as any).ctxTag('first'))).toBe('first:true');
  expect(await page.evaluate(() => (window as any).ctxMul(6, 7))).toBe(42);

  const page2 = await context.newPage();
  await page2.goto('/page2');
  expect(await page2.evaluate(() => (window as any).ctxTag('second'))).toBe('second:true');
  expect(await page2.evaluate(() => (window as any).ctxMul(3, 9))).toBe(27);
  // Page-only binding from page1 must not leak onto page2.
  expect(await page2.evaluate(() => typeof (window as any).pageOnly)).toBe('undefined');
  expect(seenPages.length).toBe(2);
  expect(seenPages[0]).toContain('/page1');
  expect(seenPages[1]).toContain('/page2');
  await page2.close();
});

test('exposeBinding works from a same-origin iframe', async ({ page }) => {
  await page.exposeBinding('fromFrame', (source, msg: string) => ({
    msg,
    frameName: source.frame.name(),
    isMain: source.frame === page.mainFrame(),
  }));
  await page.goto('/with-iframe');

  const res = await page.evaluate(async () => {
    const iframe = document.querySelector('iframe') as HTMLIFrameElement;
    return await (iframe.contentWindow as any).fromFrame('inside-child');
  });
  expect(res.msg).toBe('inside-child');
  expect(res.isMain).toBe(false);
  expect(res.frameName).toBe('child-frame');
});
"#,
    );

    let report = env.test_json(&[]);
    assert_all_passed(&report, 6 * PROJECTS.len());
}
