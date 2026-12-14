//! `page.exposeFunction()` / `page.exposeBinding()` and `context.exposeFunction()` /
//! `context.exposeBinding()` (issue #36): dual-engine E2E tests covering Chromium and (on macOS)
//! WebKit.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

#[cfg(target_os = "macos")]
const PROJECTS: &[&str] = &["chromium", "webkit"];
#[cfg(not(target_os = "macos"))]
const PROJECTS: &[&str] = &["chromium"];

fn start_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { continue };
            std::thread::spawn(move || {
                let mut data = Vec::new();
                let mut buf = [0u8; 8192];
                loop {
                    let Ok(n) = socket.read(&mut buf) else { return };
                    if n == 0 {
                        return;
                    }
                    data.extend_from_slice(&buf[..n]);
                    if data.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&data).to_string();
                let path = head
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .split('?')
                    .next()
                    .unwrap_or("/")
                    .to_string();

                let (status, ctype, body): (&str, &str, Vec<u8>) = match path.as_str() {
                    "/page1" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<!doctype html><html><head><title>Page 1</title></head><body><h1>Page 1</h1></body></html>".to_vec(),
                    ),
                    "/page2" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<!doctype html><html><head><title>Page 2</title></head><body><h1>Page 2</h1></body></html>".to_vec(),
                    ),
                    "/with-iframe" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<!doctype html><html><head><title>Parent</title></head><body><iframe name=\"child-frame\" src=\"/child\"></iframe></body></html>".to_vec(),
                    ),
                    "/child" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<!doctype html><html><head><title>Child</title></head><body><p>Child</p></body></html>".to_vec(),
                    ),
                    "/favicon.ico" => ("204 No Content", "image/x-icon", Vec::new()),
                    _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
                };

                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes());
                let _ = socket.write_all(&body);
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
        let dir =
            std::env::temp_dir().join(format!("pr-expose-fn-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let runtime_dir = dir.join("runtime");
        let project_dir = dir.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        let env = Self {
            runtime_dir,
            project_dir,
        };
        env.write(
            "playright.config.ts",
            &format!(
                "import {{ defineConfig }} from '@crewkit/playright';\n\
                 export default defineConfig({{\n  testDir: './tests',\n  workers: 1,\n  \
                 use: {{ baseURL: '{base}' }},\n  projects: [\n{projects}  ],\n}});\n",
                projects = PROJECTS
                    .iter()
                    .map(|p| format!("    {{ name: '{p}', use: {{ engine: '{p}' }} }},\n"))
                    .collect::<String>()
            ),
        );
        env
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.project_dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn command(&self, args: &[&str]) -> StdCommand {
        let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_playright"));
        cmd.args(args)
            .current_dir(&self.project_dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env("PLAYRIGHT_MAX_HOT_TABS", "6")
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
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args)
            .output()
            .expect("failed to execute playright")
    }

    fn test_json(&self, args: &[&str]) -> Value {
        let mut full = vec!["test"];
        full.extend_from_slice(args);
        full.push("--json");
        let out = self.run(&full);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let start = stdout.find("{\n  \"stats\"").unwrap_or_else(|| {
            panic!(
                "no JSON report for {args:?}:\n{}{}",
                stdout,
                String::from_utf8_lossy(&out.stderr)
            )
        });
        serde_json::from_str(&stdout[start..])
            .unwrap_or_else(|e| panic!("bad JSON report for {args:?}: {e}\n{stdout}"))
    }
}

impl Drop for RunnerEnv {
    fn drop(&mut self) {
        let _ = self.command(&["daemon", "stop"]).output();
        if let Some(root) = self.runtime_dir.parent() {
            let _ = std::fs::remove_dir_all(root);
        }
    }
}

fn assert_all_passed(report: &Value, expected_min: usize) {
    let passed = report["stats"]["passed"].as_u64().unwrap_or(0) as usize;
    let failed = report["stats"]["failed"].as_u64().unwrap_or(0);
    assert_eq!(failed, 0, "expected 0 failures, report:\n{report:#}");
    assert!(
        passed >= expected_min,
        "expected >= {expected_min} passed, got {passed}, report:\n{report:#}"
    );
}

#[test]
fn expose_function_and_binding_dual_engine_e2e() {
    let base = start_server();
    let env = RunnerEnv::new("e2e", &base);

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
