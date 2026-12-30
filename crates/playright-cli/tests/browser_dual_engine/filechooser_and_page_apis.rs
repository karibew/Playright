//! E2E tests for issues #44 (`page.on('filechooser')` / `waitForEvent('filechooser')`) and #51
//! (`page.bringToFront()`, `page.opener()`, `page.workers()`, `context.serviceWorkers()`).
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use crate::common::{
    assert_passed_on_all_engines_exact as assert_all_passed, respond, start_http_server, RunnerEnv,
};

fn start_server() -> String {
    start_http_server(|socket, req| {
        let (status, ctype, body) = match req.path.as_str() {
            "/upload" => (
                "200 OK",
                "text/html; charset=utf-8",
                r#"<!doctype html>
<html>
<body>
  <input id="single" type="file" />
  <input id="multi" type="file" multiple />
  <button id="dynamic-btn">Dynamic Upload</button>
  <div id="out"></div>
  <script>
    const out = document.getElementById('out');
    for (const id of ['single', 'multi']) {
      document.getElementById(id).addEventListener('change', (e) => {
        const names = Array.from(e.target.files).map(f => f.name + ':' + f.type);
        out.textContent = id + '=' + names.join(',');
      });
    }
    document.getElementById('dynamic-btn').addEventListener('click', () => {
      const inp = document.createElement('input');
      inp.type = 'file';
      inp.addEventListener('change', () => {
        out.textContent = 'dynamic=' + Array.from(inp.files).map(f => f.name).join(',');
      });
      inp.click();
    });
  </script>
</body>
</html>"#,
            ),
            "/opener" => (
                "200 OK",
                "text/html; charset=utf-8",
                r#"<!doctype html>
<html>
<head><title>Opener</title></head>
<body>
  <button id="open-popup" onclick="window.open('/popup', '_blank')">Open Popup</button>
  <button id="open-noopener" onclick="window.open('/popup', '_blank', 'noopener')">Open Noopener</button>
</body>
</html>"#,
            ),
            "/popup" => (
                "200 OK",
                "text/html; charset=utf-8",
                "<!doctype html><html><head><title>Popup</title></head><body><h1>Popup</h1></body></html>",
            ),
            "/worker-page" => (
                "200 OK",
                "text/html; charset=utf-8",
                r#"<!doctype html>
<html>
<head><title>Workers</title></head>
<body>
  <script>
    window.__spawnWorker = () => {
      window.__w = new Worker('/worker.js');
      return true;
    };
    window.__killWorker = () => {
      if (window.__w) {
        window.__w.terminate();
        window.__w = null;
      }
    };
  </script>
</body>
</html>"#,
            ),
            "/worker.js" => (
                "200 OK",
                "application/javascript; charset=utf-8",
                "self.workerGreeting = 'hello-from-worker'; self.onmessage = (e) => self.postMessage(e.data);",
            ),
            "/sw-page" => (
                "200 OK",
                "text/html; charset=utf-8",
                r#"<!doctype html>
<html>
<head><title>ServiceWorker</title></head>
<body>
  <script>
    window.__registerSW = async () => {
      const reg = await navigator.serviceWorker.register('/sw.js');
      await navigator.serviceWorker.ready;
      return reg.scope;
    };
  </script>
</body>
</html>"#,
            ),
            "/sw.js" => (
                "200 OK",
                "application/javascript; charset=utf-8",
                "self.swVersion = 'v1-sw'; self.addEventListener('install', () => self.skipWaiting()); self.addEventListener('activate', (e) => e.waitUntil(self.clients.claim()));",
            ),
            "/favicon.ico" => ("204 No Content", "image/x-icon", ""),
            _ => ("404 Not Found", "text/plain", "not found"),
        };
        respond(socket, status, ctype, body);
    })
}

fn new_env(name: &str, base: &str) -> RunnerEnv {
    RunnerEnv::with_shared_engines("pr-fc-apis", name, Some(base))
}

const FILECHOOSER_AND_PAGE_APIS_SPEC: &str = r#"import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { test, expect, type FileChooser } from '@crewkit/playright';

test('filechooser waitForEvent and on with paths, buffers, and dynamic input', async ({ page, browserName }) => {
  if (browserName !== 'chromium') return;
  await page.goto('/upload');

  const tmpFile = path.join(os.tmpdir(), `pr-fc-${Date.now()}.txt`);
  await fs.writeFile(tmpFile, 'hello filechooser', 'utf8');
  try {
    // 1. Single file input via waitForEvent('filechooser') + disk path
    const fcPromise = page.waitForEvent('filechooser');
    await page.locator('#single').click();
    const fc = await fcPromise;
    expect(fc.page() === page).toBe(true);
    expect(fc.isMultiple()).toBe(false);
    expect(await fc.element().getAttribute('id')).toBe('single');

    // Non-multiple rejects multiple files
    let multiErr = '';
    try {
      await fc.setFiles([tmpFile, tmpFile]);
    } catch (e) {
      multiErr = String((e as Error).message);
    }
    expect(multiErr).toContain('Non-multiple file input');

    await fc.setFiles(tmpFile);
    await expect(page.locator('#out')).toContainText(`single=${path.basename(tmpFile)}`);

    // 2. Multiple file input via page.on('filechooser') + in-memory FilePayload buffers
    const seen: FileChooser[] = [];
    const listener = async (chooser: FileChooser) => {
      seen.push(chooser);
      await chooser.setFiles([
        { name: 'a.txt', mimeType: 'text/plain', buffer: Buffer.from('aaa') },
        { name: 'b.json', mimeType: 'application/json', buffer: Buffer.from('{}') },
      ]);
    };
    page.on('filechooser', listener);
    await page.locator('#multi').click();
    await expect(page.locator('#out')).toHaveText('multi=a.txt:text/plain,b.json:application/json');
    expect(seen.length).toBe(1);
    expect(seen[0].isMultiple()).toBe(true);
    page.off('filechooser', listener);

    // 3. Dynamically-created detached <input type="file">
    const dynPromise = page.waitForEvent('filechooser');
    await page.locator('#dynamic-btn').click();
    const dynFc = await dynPromise;
    await dynFc.setFiles({ name: 'dyn.txt', mimeType: 'text/plain', buffer: Buffer.from('dyn') });
    await expect(page.locator('#out')).toHaveText('dynamic=dyn.txt');
  } finally {
    await fs.unlink(tmpFile).catch(() => {});
  }
});

test('page.bringToFront and page.opener', async ({ page, context, browserName }) => {
  await page.goto('/opener');
  expect(await page.opener()).toBeNull();

  const second = await context.newPage();
  await second.goto('/popup');
  expect(await second.opener()).toBeNull();

  if (browserName === 'chromium' || process.platform === 'linux') {
    await page.bringToFront();
    await second.bringToFront();
    await page.bringToFront();
  } else {
    let msg = '';
    try {
      await page.bringToFront();
    } catch (e) {
      msg = String((e as Error).message);
    }
    expect(msg).toContain('not supported');
  }
  await second.close();

  // Popup opened via window.open has opener === page
  const popupPromise = page.waitForEvent('popup');
  await page.locator('#open-popup').click();
  const popup = await popupPromise;
  expect((await popup.opener()) === page).toBe(true);
  await popup.close();

  // Popup opened with noopener has opener === null
  const noopenerPromise = page.waitForEvent('popup');
  await page.locator('#open-noopener').click();
  const noopenerPopup = await noopenerPromise;
  expect(await noopenerPopup.opener()).toBeNull();
  await noopenerPopup.close();
});

test('page.workers and context.serviceWorkers', async ({ page, context, browserName }) => {
  if (browserName !== 'chromium') {
    expect(page.workers()).toEqual([]);
    expect(context.serviceWorkers()).toEqual([]);
    return;
  }

  await page.goto('/worker-page');
  expect(page.workers()).toEqual([]);

  const workerPromise = page.waitForEvent('worker');
  await page.evaluate(() => (window as any).__spawnWorker());
  const worker = await workerPromise;
  expect(worker.url()).toContain('/worker.js');
  expect(page.workers()).toContain(worker);
  expect(await worker.evaluate(() => (self as any).workerGreeting)).toBe('hello-from-worker');
  expect(await worker.evaluate((n: number) => n * 2, 21)).toBe(42);

  const closePromise = worker.waitForEvent('close');
  await page.evaluate(() => (window as any).__killWorker());
  const closedWorker = await closePromise;
  expect(closedWorker).toBe(worker);
  expect(page.workers().length).toBe(0);

  // Service worker on context
  await page.goto('/sw-page');
  const swPromise = context.waitForEvent('serviceworker');
  await page.evaluate(() => (window as any).__registerSW());
  const sw = await swPromise;
  expect(sw.url()).toContain('/sw.js');
  expect(context.serviceWorkers()).toContain(sw);
  expect(await sw.evaluate(() => (self as any).swVersion)).toBe('v1-sw');
});
"#;

#[test]
fn filechooser_and_page_apis_end_to_end() {
    let base = start_server();
    let env = new_env("e2e", &base);
    env.write(
        "tests/filechooser_and_page_apis.spec.ts",
        FILECHOOSER_AND_PAGE_APIS_SPEC,
    );
    let report = env.test_json(&["tests/filechooser_and_page_apis.spec.ts"]);
    assert_all_passed(
        &report,
        &[
            "filechooser waitForEvent and on with paths, buffers, and dynamic input",
            "page.bringToFront and page.opener",
            "page.workers and context.serviceWorkers",
        ],
    );
}
