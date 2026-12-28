//! Full `page.screenshot(options)` & `locator.screenshot(options)` parity (issue #49):
//! `clip`, `type: 'jpeg'`, `quality`, `omitBackground`, `mask`, `maskColor`,
//! `animations`, `caret`, and `scale`.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon and browser.

use crate::common::{respond, start_http_server, RunnerEnv};

fn start_server() -> String {
    start_http_server(|socket, req| {
        let (status, ctype, body) = match req.path.as_str() {
            "/shot" => (
                "200 OK",
                "text/html; charset=utf-8",
                r#"<!doctype html><html><head><title>Shot</title>
<style>
  html, body { margin: 0; padding: 0; background: #1e293b; color: #f8fafc; font-family: sans-serif; }
  #card { position: absolute; left: 20px; top: 20px; width: 200px; height: 120px; background: #2563eb; padding: 12px; box-sizing: border-box; }
  .secret { width: 80px; height: 24px; background: #ef4444; margin-bottom: 8px; }
  @keyframes pulse { from { opacity: 1; } to { opacity: 0.2; } }
  #anim { width: 60px; height: 20px; background: #22c55e; animation: pulse 1s infinite alternate; }
  #inp { margin-top: 8px; width: 120px; }
</style></head>
<body>
  <div id="card">
    <div class="secret" data-testid="s1">Secret 1</div>
    <div class="secret" data-testid="s2">Secret 2</div>
    <div id="anim">Anim</div>
    <input id="inp" value="hello" />
  </div>
</body></html>"#,
            ),
            "/transparent" => (
                "200 OK",
                "text/html; charset=utf-8",
                r#"<!doctype html><html><head><title>Transparent</title>
<style>
  html, body { margin: 0; padding: 0; background: transparent; }
  #dot { position: absolute; left: 40px; top: 40px; width: 40px; height: 40px; background: #e11d48; }
</style></head>
<body><div id="dot"></div></body></html>"#,
            ),
            "/favicon.ico" => ("204 No Content", "image/x-icon", ""),
            _ => ("404 Not Found", "text/plain", "not found"),
        };
        respond(socket, status, ctype, body);
    })
}

fn new_env(name: &str, base: &str) -> RunnerEnv {
    RunnerEnv::with_shared_config(
        "pr-shot",
        name,
        &format!(
            "import {{ defineConfig }} from '@crewkit/playright';\n\
             export default defineConfig({{\n  testDir: './tests',\n  workers: 1,\n  \
             use: {{ baseURL: '{base}', viewport: {{ width: 400, height: 300 }} }},\n  \
             projects: [\n    {{ name: 'chromium', use: {{ engine: 'chromium' }} }},\n  ],\n}});\n"
        ),
    )
}

#[test]
fn screenshot_options_format_quality_clip_mask_omit_bg_anim_caret_scale() {
    let base = start_server();
    let env = new_env("options", &base);
    env.write(
        "tests/screenshot-options.spec.ts",
        r#"import fs from 'node:fs/promises';
import path from 'node:path';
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

function pngDimensions(buf: Uint8Array): { width: number; height: number } {
  const b = Buffer.from(buf);
  expect(b.subarray(0, 8).equals(Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]))).toBe(true);
  return {
    width: b.readUInt32BE(16),
    height: b.readUInt32BE(20),
  };
}

test('png default, jpeg type, path inference, and quality validation', async ({ page }, testInfo) => {
  await page.goto('/shot');

  const png = await page.screenshot();
  const dims = pngDimensions(png);
  expect(dims.width).toBeGreaterThanOrEqual(400);
  expect(dims.height).toBeGreaterThanOrEqual(300);

  const jpgHigh = await page.screenshot({ type: 'jpeg', quality: 95 });
  const jpgLow = await page.screenshot({ type: 'jpeg', quality: 10 });
  expect(jpgHigh[0]).toBe(0xff);
  expect(jpgHigh[1]).toBe(0xd8);
  expect(jpgHigh[2]).toBe(0xff);
  expect(jpgLow[0]).toBe(0xff);
  expect(jpgLow[1]).toBe(0xd8);
  expect(jpgLow.length).toBeLessThan(jpgHigh.length);

  const jpgPath = path.join(testInfo.outputDir, 'inferred.jpg');
  const fromPath = await page.screenshot({ path: jpgPath, quality: 75 });
  expect(fromPath[0]).toBe(0xff);
  expect(fromPath[1]).toBe(0xd8);
  const diskBytes = await fs.readFile(jpgPath);
  expect(diskBytes.length).toBe(fromPath.length);

  await expectRejects(
    page.screenshot({ type: 'png', quality: 50 }),
    /quality is unsupported/i
  );
});

test('clip crops output dimensions and rejects empty clip', async ({ page }) => {
  await page.goto('/shot');

  const clipped = await page.screenshot({
    clip: { x: 20, y: 20, width: 120, height: 80 },
    scale: 'css',
  });
  const dims = pngDimensions(clipped);
  expect(dims.width).toBe(120);
  expect(dims.height).toBe(80);

  await expectRejects(
    page.screenshot({ clip: { x: 0, y: 0, width: 0, height: 50 } }),
    /Clipped area/i
  );
});

test('mask, maskColor, animations, caret, and locator.screenshot', async ({ page }) => {
  await page.goto('/shot');

  const unmasked = await page.screenshot({ scale: 'css' });
  const maskedDefault = await page.screenshot({
    mask: [page.locator('.secret')],
    scale: 'css',
  });
  const maskedGreen = await page.screenshot({
    mask: [page.locator('.secret')],
    maskColor: '#00ff00',
    scale: 'css',
  });
  expect(Buffer.from(unmasked).equals(Buffer.from(maskedDefault))).toBe(false);
  expect(Buffer.from(maskedDefault).equals(Buffer.from(maskedGreen))).toBe(false);

  const cardShot = await page.locator('#card').screenshot({
    mask: [page.getByTestId('s1')],
    maskColor: 'rgb(255, 255, 0)',
    animations: 'disabled',
    caret: 'hide',
    scale: 'css',
  });
  const cardDims = pngDimensions(cardShot);
  expect(cardDims.width).toBe(200);
  expect(cardDims.height).toBe(120);

  // Verify temporary animation/caret styles were cleaned up
  const leftover = await page.evaluate(() => ({
    anim: !!document.getElementById('__pr_freeze_anim'),
    caret: !!document.getElementById('__pr_hide_caret'),
  }));
  expect(leftover.anim).toBe(false);
  expect(leftover.caret).toBe(false);

  // caret: 'initial' also succeeds cleanly
  const withCaret = await page.screenshot({ caret: 'initial', animations: 'allow' });
  expect(pngDimensions(withCaret).width).toBeGreaterThanOrEqual(400);
});

test('omitBackground produces different PNG on transparent page', async ({ page }) => {
  await page.goto('/transparent');

  const opaque = await page.screenshot({ omitBackground: false, scale: 'css' });
  const transparent = await page.screenshot({ omitBackground: true, scale: 'css' });
  expect(pngDimensions(opaque)).toEqual({ width: 400, height: 300 });
  expect(pngDimensions(transparent)).toEqual({ width: 400, height: 300 });
  expect(Buffer.from(opaque).equals(Buffer.from(transparent))).toBe(false);
});

test('scale css vs device on high-DPR context', async ({ browser }) => {
  const ctx = await browser.newContext({
    viewport: { width: 300, height: 200 },
    deviceScaleFactor: 2,
  });
  const page = await ctx.newPage();
  await page.goto('/shot');

  const deviceShot = await page.screenshot({ scale: 'device' });
  const cssShot = await page.screenshot({ scale: 'css' });
  expect(pngDimensions(deviceShot)).toEqual({ width: 600, height: 400 });
  expect(pngDimensions(cssShot)).toEqual({ width: 300, height: 200 });

  await ctx.close();
});
"#,
    );

    let report = env.test_json(&["--project", "chromium"]);
    assert_eq!(
        report["stats"]["failed"].as_u64(),
        Some(0),
        "screenshot options suite failed: {report:#}"
    );
    assert_eq!(report["stats"]["passed"].as_u64(), Some(5));
}
