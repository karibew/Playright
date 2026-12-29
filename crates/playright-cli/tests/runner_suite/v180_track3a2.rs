//! Real-browser acceptance tests for PlayRight v1.8.0 Track 3A-2:
//! 1. `page.goto({ referer })` & `frame.goto({ referer })` echoed by local HTTP server
//!    (Chromium + WebKit on macOS), plus CRLF/NUL rejection.
//! 2. `locator.fill({ force, noWaitAfter })`, `locator.selectOption({ force, noWaitAfter })`,
//!    `locator.setInputFiles({ noWaitAfter })`.
//! 3. `locator.click({ delay })` & `locator.dblclick({ delay })` (measuring `mouseup - mousedown`
//!    in page JS on Chromium + WebKit).
//! 4. `locator.dragTo({ sourcePosition, targetPosition, trial, noWaitAfter })` (trial leaves
//!    element unmoved; real drag uses exact offset coordinates).
//! 5. `page.screenshot({ style })` & `expect.toHaveScreenshot({ clip, stylePath, omitBackground,
//!    maskColor, caret, scale, timeout })` including stabilizing retry loop, cropped transparent
//!    styled PNG, symlink/>1 MiB rejection, and DOM `<style>` cleanup even on error.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use crate::common::{engines, RunnerEnv};

fn spawn_t3a2_server() -> (u16, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind t3a2 server");
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    listener.set_nonblocking(true).ok();

    thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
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

                        let (status, ctype, body) = if path == "/referer-echo" {
                            let referer = headers.get("referer").cloned().unwrap_or_default();
                            let ref_json = serde_json::to_string(&referer).unwrap();
                            (
                                "200 OK",
                                "text/html; charset=utf-8",
                                format!(
                                    r#"<!doctype html><title>Ref</title>
<pre id="wire-referer"></pre>
<script>document.getElementById('wire-referer').textContent = {ref_json};</script>"#
                                ),
                            )
                        } else if path == "/frame-host" {
                            (
                                "200 OK",
                                "text/html; charset=utf-8",
                                r#"<!doctype html><title>Frame Host</title>
<iframe id="child" name="child" src="/referer-echo"></iframe>"#
                                    .to_string(),
                            )
                        } else if path == "/covered" {
                            (
                                "200 OK",
                                "text/html; charset=utf-8",
                                r#"<!doctype html><title>Covered Controls</title>
<style>
  .wrap { position: relative; width: 260px; height: 140px; }
  #covered-input { position: absolute; left: 10px; top: 10px; width: 180px; height: 28px; }
  #covered-select { position: absolute; left: 10px; top: 55px; width: 180px; height: 28px; }
  #blocker { position: absolute; inset: 0; background: rgba(0, 0, 0, 0.25); z-index: 10; }
</style>
<div class="wrap">
  <input id="covered-input" type="text" value="" />
  <select id="covered-select">
    <option value="alpha">Alpha</option>
    <option value="beta">Beta</option>
    <option value="gamma">Gamma</option>
  </select>
  <div id="blocker">Blocking Overlay</div>
</div>
<input id="upload" type="file" />
<script>
  window.__blockerClicks = 0;
  document.getElementById('blocker').addEventListener('click', () => { window.__blockerClicks++; });
</script>"#
                                    .to_string(),
                            )
                        } else if path == "/delay-click" {
                            (
                                "200 OK",
                                "text/html; charset=utf-8",
                                r#"<!doctype html><title>Delay Click</title>
<button id="hold-btn" style="width:160px;height:48px;">Hold Me</button>
<script>
  window.__holds = [];
  window.__downTs = null;
  const btn = document.getElementById('hold-btn');
  btn.addEventListener('mousedown', () => { window.__downTs = performance.now(); });
  btn.addEventListener('mouseup', () => {
    if (window.__downTs !== null) {
      window.__holds.push(performance.now() - window.__downTs);
      window.__downTs = null;
    }
  });
</script>"#
                                    .to_string(),
                            )
                        } else if path == "/drag" {
                            (
                                "200 OK",
                                "text/html; charset=utf-8",
                                r#"<!doctype html><title>Drag Positions</title>
<style>
  html, body { margin: 0; padding: 0; }
  #src { position: absolute; left: 40px; top: 40px; width: 100px; height: 100px; background: #3b82f6; }
  #dst { position: absolute; left: 220px; top: 80px; width: 120px; height: 120px; background: #10b981; }
</style>
<div id="src">Source</div>
<div id="dst">Target</div>
<script>
  window.__dragLog = { down: null, up: null, moved: false };
  const src = document.getElementById('src');
  const dst = document.getElementById('dst');
  let dragging = false;
  src.addEventListener('mousedown', (e) => {
    dragging = true;
    window.__dragLog.down = { x: e.clientX, y: e.clientY };
  });
  window.addEventListener('mouseup', (e) => {
    if (!dragging) return;
    dragging = false;
    window.__dragLog.up = { x: e.clientX, y: e.clientY };
    const r = dst.getBoundingClientRect();
    if (e.clientX >= r.left && e.clientX <= r.right && e.clientY >= r.top && e.clientY <= r.bottom) {
      window.__dragLog.moved = true;
      dst.textContent = 'Dropped';
    }
  });
</script>"#
                                    .to_string(),
                            )
                        } else if path == "/styled-shot" {
                            (
                                "200 OK",
                                "text/html; charset=utf-8",
                                r#"<!doctype html><title>Styled Shot</title>
<style>
  html, body { margin: 0; padding: 0; background: transparent; }
  #swatch { position: absolute; left: 20px; top: 20px; width: 80px; height: 60px; background: #ef4444; }
  #mask-me { position: absolute; left: 110px; top: 20px; width: 40px; height: 40px; background: #f59e0b; }
</style>
<div id="swatch"></div>
<div id="mask-me"></div>"#
                                    .to_string(),
                            )
                        } else if path.starts_with("/stabilize") {
                            let instant = path.contains("instant=1");
                            let script = if instant {
                                "document.getElementById('panel').style.background = '#2563eb';"
                            } else {
                                "setTimeout(() => { document.getElementById('panel').style.background = '#2563eb'; }, 600);"
                            };
                            (
                                "200 OK",
                                "text/html; charset=utf-8",
                                format!(
                                    r#"<!doctype html><title>Stabilize</title>
<style>
  html, body {{ margin: 0; padding: 0; background: #ffffff; }}
  #panel {{ position: absolute; left: 10px; top: 10px; width: 120px; height: 80px; background: #ef4444; }}
</style>
<div id="panel"></div>
<script>{script}</script>"#
                                ),
                            )
                        } else {
                            ("404 Not Found", "text/plain", "not found".to_string())
                        };

                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
    (port, stop)
}

#[test]
fn track3a2_options_and_screenshot_parity() {
    let (port, stop) = spawn_t3a2_server();
    let base = format!("http://127.0.0.1:{port}");
    let active = engines();
    let projects_entries: String = active
        .iter()
        .map(|e| format!("    {{ name: '{e}', use: {{ engine: '{e}' }} }},\n"))
        .collect();
    let projects_cfg = format!("projects: [\n{projects_entries}  ]");
    let env = RunnerEnv::with_shared_config(
        "pr-t3a2",
        "options",
        &format!(
            "import {{ defineConfig }} from '@crewkit/playright';\n\
             export default defineConfig({{\n  testDir: './tests',\n  fullyParallel: true,\n  workers: 3,\n  \
             use: {{ baseURL: '{base}', viewport: {{ width: 400, height: 300 }} }},\n  \
             {projects_cfg},\n}});\n"
        ),
    );

    // Custom CSS files for stylePath tests
    env.write("styles/swatch-blue.css", "#swatch { background: #1d4ed8 !important; }\n");
    env.write("styles/swatch-border.css", "#swatch { border-radius: 0px !important; opacity: 1 !important; }\n");

    env.write(
        "tests/t3a2.spec.ts",
        r#"import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import zlib from 'node:zlib';
import { test, expect } from '@crewkit/playright';

async function expectRejects(fn: () => Promise<unknown>, pattern: RegExp): Promise<void> {
  let caught: unknown;
  try {
    await fn();
  } catch (err) {
    caught = err;
  }
  expect(caught).toBeDefined();
  expect(String(caught)).toMatch(pattern);
}

/** Parses an RGB8 or RGBA8 PNG buffer (non-interlaced) to inspect dimensions, colorType, and pixel (x, y). */
function readPngPixel(buf: Uint8Array, px: number, py: number): { width: number; height: number; colorType: number; rgba: [number, number, number, number] } {
  const b = Buffer.from(buf);
  expect(b.subarray(0, 8).equals(Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]))).toBe(true);
  const width = b.readUInt32BE(16);
  const height = b.readUInt32BE(20);
  const colorType = b[25];
  expect(colorType === 2 || colorType === 6).toBe(true);
  const bpp = colorType === 6 ? 4 : 3;
  const idats: Buffer[] = [];
  let off = 8;
  while (off + 8 <= b.length) {
    const len = b.readUInt32BE(off);
    const type = b.subarray(off + 4, off + 8).toString('ascii');
    if (type === 'IDAT') idats.push(b.subarray(off + 8, off + 8 + len));
    off += 12 + len;
    if (type === 'IEND') break;
  }
  const raw = zlib.inflateSync(Buffer.concat(idats));
  const stride = width * bpp;
  const recon = Buffer.alloc(height * stride);
  const paeth = (a: number, bv: number, c: number) => {
    const p = a + bv - c;
    const pa = Math.abs(p - a), pb = Math.abs(p - bv), pc = Math.abs(p - c);
    return pa <= pb && pa <= pc ? a : pb <= pc ? bv : c;
  };
  for (let y = 0; y < height; y++) {
    const filter = raw[y * (stride + 1)];
    const rowStart = y * (stride + 1) + 1;
    const outStart = y * stride;
    for (let x = 0; x < stride; x++) {
      const val = raw[rowStart + x];
      const left = x >= bpp ? recon[outStart + x - bpp] : 0;
      const up = y > 0 ? recon[outStart - stride + x] : 0;
      const upLeft = x >= bpp && y > 0 ? recon[outStart - stride + x - bpp] : 0;
      let r = val;
      if (filter === 1) r = (val + left) & 0xff;
      else if (filter === 2) r = (val + up) & 0xff;
      else if (filter === 3) r = (val + ((left + up) >> 1)) & 0xff;
      else if (filter === 4) r = (val + paeth(left, up, upLeft)) & 0xff;
      recon[outStart + x] = r;
    }
  }
  const idx = (py * width + px) * bpp;
  return {
    width,
    height,
    colorType,
    rgba: [recon[idx], recon[idx + 1], recon[idx + 2], bpp === 4 ? recon[idx + 3] : 255],
  };
}

test('page.goto and frame.goto send referer and reject CRLF/NUL', async ({ page, browserName }) => {
  const customRef = 'https://referrer.playright.test/from-page';
  await page.goto('/referer-echo', { referer: customRef });
  await expect(page.locator('#wire-referer')).toHaveText(customRef);

  // mainFrame().goto({ referer }) on both Chromium and WebKit
  const mainFrameRef = 'https://referrer.playright.test/from-main-frame';
  await page.mainFrame().goto(`${new URL(page.url()).origin}/referer-echo`, { referer: mainFrameRef });
  await expect(page.locator('#wire-referer')).toHaveText(mainFrameRef);

  // Reject CRLF and NUL in referer
  await expectRejects(
    () => page.goto('/referer-echo', { referer: 'https://evil.test/\r\nX-Injected: 1' }),
    /referer/i
  );
  await expectRejects(
    () => page.goto('/referer-echo', { referer: 'https://evil.test/\0bad' }),
    /referer/i
  );

  // Child frame.goto({ referer }) via CDP Page.navigate(frameId, referrer)
  if (browserName === 'chromium') {
    await page.goto('/frame-host');
    const child = page.frame({ name: 'child' });
    expect(child).not.toBeNull();
    const frameRef = 'https://referrer.playright.test/from-frame';
    await child!.goto(`${new URL(page.url()).origin}/referer-echo`, { referer: frameRef });
    await expect(page.frameLocator('#child').locator('#wire-referer')).toHaveText(frameRef);
  }
});

test('fill and selectOption force bypasses overlay while non-force fails, setInputFiles accepts noWaitAfter', async ({ page }) => {
  await page.goto('/covered');

  // Without force, obscured controls must fail
  await expectRejects(
    () => page.locator('#covered-input').fill('nope', { timeout: 400 }),
    /obscured/i
  );
  await expectRejects(
    () => page.locator('#covered-select').selectOption('beta', { timeout: 400 }),
    /obscured/i
  );

  // With force: true, both succeed without clicking the blocker overlay
  await page.locator('#covered-input').fill('forced-value', { force: true, noWaitAfter: true });
  await expect(page.locator('#covered-input')).toHaveValue('forced-value');
  const blockerClicks = await page.evaluate(() => (window as any).__blockerClicks);
  expect(blockerClicks).toBe(0);

  const selected = await page.locator('#covered-select').selectOption('gamma', { force: true, noWaitAfter: true });
  expect(selected).toEqual(['gamma']);
  await expect(page.locator('#covered-select')).toHaveValue('gamma');

  // setInputFiles({ noWaitAfter: true })
  await page.locator('#upload').setInputFiles(
    { name: 'hello.txt', mimeType: 'text/plain', buffer: Buffer.from('hi') },
    { noWaitAfter: true }
  );
  const fileName = await page.locator('#upload').evaluate((el: HTMLInputElement) => el.files?.[0]?.name ?? '');
  expect(fileName).toBe('hello.txt');
});

test('click and dblclick delay holds between mousedown and mouseup', async ({ page }) => {
  await page.goto('/delay-click');

  await page.locator('#hold-btn').click({ delay: 120 });
  const clickHolds = await page.evaluate(() => (window as any).__holds as number[]);
  expect(clickHolds.length).toBe(1);
  expect(clickHolds[0]).toBeGreaterThanOrEqual(100);

  await page.evaluate(() => { (window as any).__holds = []; });
  await page.locator('#hold-btn').dblclick({ delay: 75 });
  const dblHolds = await page.evaluate(() => (window as any).__holds as number[]);
  expect(dblHolds.length).toBe(2);
  expect(dblHolds[0]).toBeGreaterThanOrEqual(60);
  expect(dblHolds[1]).toBeGreaterThanOrEqual(60);
});

test('dragTo trial checks actionability without moving and sourcePosition/targetPosition use exact offsets', async ({ page }) => {
  await page.goto('/drag');

  // trial: true runs actionability checks without firing mousedown/mouseup or moving
  await page.locator('#src').dragTo(page.locator('#dst'), {
    sourcePosition: { x: 12, y: 18 },
    targetPosition: { x: 24, y: 30 },
    trial: true,
    noWaitAfter: true,
  });
  const afterTrial = await page.evaluate(() => (window as any).__dragLog);
  expect(afterTrial).toEqual({ down: null, up: null, moved: false });

  // trial: true still fails when target does not exist
  await expectRejects(
    () => page.locator('#src').dragTo(page.locator('#missing-dst'), { trial: true, timeout: 300 }),
    /matched 0 elements/i
  );

  // Real drag uses exact sourcePosition & targetPosition offsets
  // #src is at (40, 40), #dst is at (220, 80)
  await page.locator('#src').dragTo(page.locator('#dst'), {
    sourcePosition: { x: 12, y: 18 },
    targetPosition: { x: 24, y: 30 },
    noWaitAfter: true,
  });
  const afterReal = await page.evaluate(() => (window as any).__dragLog);
  expect(afterReal.moved).toBe(true);
  expect(Math.abs(afterReal.down.x - 52)).toBeLessThanOrEqual(2);
  expect(Math.abs(afterReal.down.y - 58)).toBeLessThanOrEqual(2);
  expect(Math.abs(afterReal.up.x - 244)).toBeLessThanOrEqual(2);
  expect(Math.abs(afterReal.up.y - 110)).toBeLessThanOrEqual(2);
});

test('page.screenshot style and toHaveScreenshot clip, stylePath, omitBackground, cleanup, and timeout polling', async ({ page, browserName }) => {
  test.skip(browserName !== 'chromium', 'pixel-level alpha PNG & visual baseline assertions run on chromium');
  await page.goto('/styled-shot');

  // 1. page.screenshot({ style }) alters rendered swatch color and cleans up <style>
  const unstyled = await page.screenshot({ scale: 'css' });
  const styled = await page.screenshot({
    style: '#swatch { background: #22c55e !important; }',
    scale: 'css',
  });
  expect(Buffer.from(unstyled).equals(Buffer.from(styled))).toBe(false);
  const swatchPx = readPngPixel(styled, 40, 40);
  expect(swatchPx.rgba[1]).toBeGreaterThan(150); // green channel high
  expect(swatchPx.rgba[0]).toBeLessThan(80);     // red channel low

  const leakedAfterShot = await page.evaluate(() =>
    document.querySelectorAll('[data-playright-style], #__pr_freeze_anim, #__pr_hide_caret').length
  );
  expect(leakedAfterShot).toBe(0);

  // Oversized style (> 1 MiB) rejected before RPC
  await expectRejects(
    () => page.screenshot({ style: 'a'.repeat(1024 * 1024 + 16) }),
    /maximum size/i
  );

  // 2. expect.toHaveScreenshot({ clip, stylePath, omitBackground: true, mask, maskColor, caret, scale })
  // Create baseline first (first run writes actual and fails as designed, then second run passes!)
  const clip = { x: 0, y: 0, width: 160, height: 100 };
  const shotOpts = {
    clip,
    stylePath: ['styles/swatch-blue.css', 'styles/swatch-border.css'],
    omitBackground: true,
    mask: [page.locator('#mask-me')],
    maskColor: '#00ff00',
    caret: 'hide' as const,
    scale: 'css' as const,
  };
  let firstErr: unknown;
  try {
    await expect(page).toHaveScreenshot('styled-card.png', shotOpts);
  } catch (err) {
    firstErr = err;
  }
  expect(String(firstErr)).toContain("A snapshot doesn't exist at");

  // Verify generated baseline is a real cropped transparent styled PNG!
  const baselinePng = path.join(
    process.cwd(),
    'tests/__screenshots__/t3a2.spec.ts/chromium-styled-card.png'
  );
  const rawBaseline = fs.readFileSync(baselinePng);
  const corner = readPngPixel(rawBaseline, 2, 2);
  expect(corner.colorType).toBe(6); // RGBA alpha-preserving PNG
  expect(corner.width).toBe(160);
  expect(corner.height).toBe(100);
  expect(corner.rgba[3]).toBe(0); // transparent corner from omitBackground: true
  const blueSwatch = readPngPixel(rawBaseline, 40, 40);
  expect(blueSwatch.rgba[2]).toBeGreaterThan(180); // blue from styles/swatch-blue.css
  const greenMask = readPngPixel(rawBaseline, 125, 35);
  expect(greenMask.rgba).toEqual([0, 255, 0, 255]); // custom maskColor #00ff00

  // Second run matches baseline cleanly!
  await expect(page).toHaveScreenshot('styled-card.png', shotOpts);

  // 3. DOM <style> cleanup even on capture error (missing locator)
  await expectRejects(
    () =>
      expect(page.locator('#does-not-exist')).toHaveScreenshot('never.png', {
        stylePath: 'styles/swatch-blue.css',
        timeout: 0,
      }),
    /not visible/i
  );
  const leakedAfterErr = await page.evaluate(() =>
    document.querySelectorAll('[data-playright-style], #__pr_freeze_anim, #__pr_hide_caret').length
  );
  expect(leakedAfterErr).toBe(0);

  // 4. Security: symlink stylePath and oversized > 1 MiB stylePath rejected before RPC
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-t3a2-css-'));
  try {
    const targetCss = path.join(tmpDir, 'real.css');
    const linkCss = path.join(tmpDir, 'link.css');
    const bigCss = path.join(tmpDir, 'big.css');
    fs.writeFileSync(targetCss, 'body { color: red; }');
    fs.symlinkSync(targetCss, linkCss);
    fs.writeFileSync(bigCss, '/* ' + 'x'.repeat(1024 * 1024 + 32) + ' */');

    await expectRejects(
      () => expect(page).toHaveScreenshot('sym.png', { stylePath: linkCss }),
      /regular file/i
    );
    await expectRejects(
      () => expect(page).toHaveScreenshot('big.png', { stylePath: bigCss }),
      /maximum total size/i
    );
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }

  // 5. Real retry/polling loop honoring timeout:
  // First seed baseline from the already-stabilized page (/stabilize?instant=1)
  await page.goto('/stabilize?instant=1');
  try {
    await expect(page).toHaveScreenshot('stabilize.png', {
      clip: { x: 0, y: 0, width: 140, height: 100 },
      scale: 'css',
      timeout: 0,
    });
  } catch (err) {
    expect(String(err)).toContain("A snapshot doesn't exist at");
  }

  // Now navigate to /stabilize (turns blue after 600ms):
  // - timeout: 150 MUST fail
  await page.goto('/stabilize', { waitUntil: 'domcontentloaded' });
  await expectRejects(
    () =>
      expect(page).toHaveScreenshot('stabilize.png', {
        clip: { x: 0, y: 0, width: 140, height: 100 },
        scale: 'css',
        timeout: 150,
      }),
    /Screenshot mismatch/i
  );

  // - timeout: 2500 MUST pass by polling until the panel stabilizes after ~600ms
  await page.goto('/stabilize', { waitUntil: 'domcontentloaded' });
  await expect(page).toHaveScreenshot('stabilize.png', {
    clip: { x: 0, y: 0, width: 140, height: 100 },
    scale: 'css',
    timeout: 2500,
  });
});
"#,
    );

    let report = env.test_json(&[]);
    stop.store(true, Ordering::Relaxed);
    assert_eq!(
        report["stats"]["failed"].as_u64(),
        Some(0),
        "Track 3A-2 acceptance suite failed: {report:#}"
    );
    let expected_passed: u64 = active.iter().map(|e| if *e == "chromium" { 5 } else { 4 }).sum();
    assert_eq!(
        report["stats"]["passed"].as_u64(),
        Some(expected_passed),
        "unexpected passed count: {report:#}"
    );
}
