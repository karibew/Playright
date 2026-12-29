import fs from 'node:fs';
import path from 'node:path';
import zlib from 'node:zlib';
import { test, expect } from '@playwright/test';

const PNG_SIGNATURE = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);

function parsePngMeta(buf: Buffer): {
  width: number;
  height: number;
  bitDepth: number;
  colorType: number;
  topLeftRgba: [number, number, number, number] | null;
} {
  if (buf.length < 33 || !buf.subarray(0, 8).equals(PNG_SIGNATURE)) {
    throw new Error('Buffer is not a valid PNG');
  }
  const width = buf.readUInt32BE(16);
  const height = buf.readUInt32BE(20);
  const bitDepth = buf[24];
  const colorType = buf[25];

  const idatChunks: Buffer[] = [];
  let offset = 8;
  while (offset + 12 <= buf.length) {
    const length = buf.readUInt32BE(offset);
    const type = buf.subarray(offset + 4, offset + 8).toString('ascii');
    const dataStart = offset + 8;
    const dataEnd = dataStart + length;
    if (dataEnd + 4 > buf.length) break;
    if (type === 'IDAT') idatChunks.push(buf.subarray(dataStart, dataEnd));
    offset = dataEnd + 4;
    if (type === 'IEND') break;
  }

  let topLeftRgba: [number, number, number, number] | null = null;
  if (bitDepth === 8 && (colorType === 6 || colorType === 2) && idatChunks.length > 0) {
    const raw = zlib.inflateSync(Buffer.concat(idatChunks));
    // Scanline 0 byte 0 is the PNG filter byte; the first pixel's channels follow
    // immediately and are identical to raw bytes under every PNG filter type (0..4)
    // because left/upper neighbors are 0.
    if (colorType === 6 && raw.length >= 5) {
      topLeftRgba = [raw[1], raw[2], raw[3], raw[4]];
    } else if (colorType === 2 && raw.length >= 4) {
      topLeftRgba = [raw[1], raw[2], raw[3], 255];
    }
  }

  return { width, height, bitDepth, colorType, topLeftRgba };
}

function writeSnapshotFile(targetPath: string, data: Buffer): void {
  fs.mkdirSync(path.dirname(targetPath), { recursive: true });
  fs.writeFileSync(targetPath, data);
}

test.describe('screenshots-expect', () => {
  test('page.screenshot({ clip }) returns PNG with exact clipped dimensions', async ({ page }) => {
    await page.goto('/screenshot-page');
    const png = await page.screenshot({
      clip: { x: 0, y: 0, width: 100, height: 60 },
      scale: 'css',
    });
    const meta = parsePngMeta(png);
    expect(meta.width).toBe(100);
    expect(meta.height).toBe(60);
  });

  test('page.screenshot({ omitBackground: true }) produces transparent PNG with zero alpha', async ({ page }) => {
    await page.goto('/screenshot-transparent');
    const png = await page.screenshot({
      omitBackground: true,
      clip: { x: 0, y: 0, width: 100, height: 100 },
      scale: 'css',
    });
    const meta = parsePngMeta(png);
    expect(meta.width).toBe(100);
    expect(meta.height).toBe(100);
    expect(meta.colorType).toBe(6);
    expect(meta.topLeftRgba).not.toBeNull();
    expect(meta.topLeftRgba![3]).toBe(0);
  });

  test('page.screenshot({ style }) applies temporary CSS during capture and cleans up DOM', async ({ page }) => {
    const bannerClip = { x: 0, y: 80, width: 40, height: 40 };
    await page.goto('/screenshot-page');

    const beforeMeta = parsePngMeta(await page.screenshot({ clip: bannerClip }));
    expect(beforeMeta.topLeftRgba).not.toBeNull();
    // #hide-me banner is red (#ef4444).
    expect(beforeMeta.topLeftRgba![0]).toBeGreaterThan(200);
    expect(beforeMeta.topLeftRgba![1]).toBeLessThan(100);
    expect(beforeMeta.topLeftRgba![2]).toBeLessThan(100);

    const stylesBefore = await page.evaluate(() => document.querySelectorAll('style').length);
    const styledPng = await page.screenshot({
      clip: bannerClip,
      style: '#hide-me { display: none !important; }',
    });
    const stylesAfter = await page.evaluate(() => document.querySelectorAll('style').length);

    const afterMeta = parsePngMeta(styledPng);
    expect(afterMeta.topLeftRgba).not.toBeNull();
    // With #hide-me hidden during capture, the white page background (#ffffff) shows through.
    expect(afterMeta.topLeftRgba![0]).toBeGreaterThan(240);
    expect(afterMeta.topLeftRgba![1]).toBeGreaterThan(240);
    expect(afterMeta.topLeftRgba![2]).toBeGreaterThan(240);
    expect(stylesAfter).toBe(stylesBefore);
    await expect(page.locator('#hide-me')).toBeVisible();
  });

  test('toHaveScreenshot({ clip }) matches cropped baseline and rejects diff inside clip', async ({ page }, testInfo) => {
    await page.goto('/screenshot-page');
    const clip = { x: 0, y: 0, width: 100, height: 60 };
    const snapPath = testInfo.snapshotPath('clip-region.png');
    writeSnapshotFile(snapPath, await page.screenshot({ clip }));

    // Mutate only outside the clip: assertion must still pass.
    await page.evaluate(() => {
      document.getElementById('outside-box')!.style.background = '#facc15';
    });
    await expect(page).toHaveScreenshot('clip-region.png', { clip });

    // Mutate inside the clip: assertion must fail.
    await page.evaluate(() => {
      document.getElementById('clip-box')!.style.background = '#f97316';
    });
    const diffErr = await expect(page)
      .toHaveScreenshot('clip-region.png', { clip, timeout: 300 })
      .catch((e: unknown) => e as Error);
    expect(diffErr).toBeInstanceOf(Error);
  });

  test('toHaveScreenshot({ stylePath }) applies external CSS file and cleans up injected style', async ({ page }, testInfo) => {
    const clip = { x: 0, y: 0, width: 260, height: 130 };
    await page.goto('/screenshot-page?nobanner=1');
    const snapPath = testInfo.snapshotPath('styled-capture.png');
    writeSnapshotFile(snapPath, await page.screenshot({ clip }));

    const cssPath = testInfo.outputPath('hide-banner.css');
    fs.mkdirSync(path.dirname(cssPath), { recursive: true });
    fs.writeFileSync(cssPath, '#hide-me { display: none !important; }\n', 'utf8');

    await page.goto('/screenshot-page');
    const stylesBefore = await page.evaluate(() => document.querySelectorAll('style').length);

    await expect(page).toHaveScreenshot('styled-capture.png', {
      clip,
      stylePath: cssPath,
    });

    const stylesAfter = await page.evaluate(() => document.querySelectorAll('style').length);
    expect(stylesAfter).toBe(stylesBefore);
    await expect(page.locator('#hide-me')).toBeVisible();
  });

  test('toHaveScreenshot({ omitBackground: true }) matches transparent baseline PNG', async ({ page }, testInfo) => {
    const clip = { x: 0, y: 0, width: 100, height: 100 };
    await page.goto('/screenshot-transparent');

    const baselinePng = await page.screenshot({ clip, omitBackground: true });
    const meta = parsePngMeta(baselinePng);
    expect(meta.colorType).toBe(6);
    expect(meta.topLeftRgba![3]).toBe(0);

    const snapPath = testInfo.snapshotPath('transparent-capture.png');
    writeSnapshotFile(snapPath, baselinePng);

    await expect(page).toHaveScreenshot('transparent-capture.png', {
      clip,
      omitBackground: true,
    });

    // Comparing with an opaque background must fail against the transparent baseline.
    const opaqueErr = await expect(page)
      .toHaveScreenshot('transparent-capture.png', {
        clip,
        omitBackground: false,
        timeout: 300,
      })
      .catch((e: unknown) => e as Error);
    expect(opaqueErr).toBeInstanceOf(Error);
  });

  test('toHaveScreenshot({ timeout }) polls until dynamic page stabilizes and rejects short timeout', async ({ page }, testInfo) => {
    const clip = { x: 0, y: 0, width: 120, height: 80 };
    await page.goto('/screenshot-stabilize?settled=1');
    const snapPath = testInfo.snapshotPath('stabilized-box.png');
    writeSnapshotFile(snapPath, await page.screenshot({ clip }));

    // Page transitions red -> green after 350ms; generous timeout should poll and pass.
    await page.goto('/screenshot-stabilize?delay=350');
    await expect(page).toHaveScreenshot('stabilized-box.png', {
      clip,
      timeout: 3_000,
    });

    // Page transitions red -> green after 1500ms; 200ms timeout must fail cleanly.
    await page.goto('/screenshot-stabilize?delay=1500');
    const timeoutErr = await expect(page)
      .toHaveScreenshot('stabilized-box.png', {
        clip,
        timeout: 200,
      })
      .catch((e: unknown) => e as Error);
    expect(timeoutErr).toBeInstanceOf(Error);
  });

  test('web-first expect assertions (toBeVisible, toHaveText, toHaveAttribute, toHaveCount, toHaveURL, toHaveTitle, expect.poll)', async ({ page }) => {
    await page.goto('/form');

    await expect(page).toHaveURL(/\/form$/);
    await expect(page).toHaveTitle('Form Controls');
    await expect(page.locator('#submit-btn')).toBeVisible();
    await expect(page.locator('#submit-btn')).toHaveText('Submit');
    await expect(page.locator('#username')).toHaveAttribute('placeholder', 'Enter username');
    await expect(page.locator('#items li')).toHaveCount(3);

    let tick = 0;
    await expect.poll(() => ++tick, { intervals: [10, 10] }).toBe(3);
  });
});
