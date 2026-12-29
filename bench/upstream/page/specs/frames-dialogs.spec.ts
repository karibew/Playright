import fs from 'node:fs/promises';
import { test, expect } from '@playwright/test';

test.describe('frames-dialogs', () => {
  test('nested iframes are exposed via page.frames() hierarchy and nested frameLocator', async ({ page }) => {
    await page.goto('/frames');

    await expect(
      page
        .frameLocator('iframe[name="child-frame"]')
        .frameLocator('iframe[name="grandchild-frame"]')
        .locator('#grandchild-text')
    ).toHaveText('Deep Leaf Frame');

    const frames = page.frames();
    const child = frames.find((f) => f.name() === 'child-frame');
    const grandchild = frames.find((f) => f.name() === 'grandchild-frame');

    expect(child).toBeDefined();
    expect(grandchild).toBeDefined();
    expect(child!.parentFrame()).toBe(page.mainFrame());
    expect(grandchild!.parentFrame()).toBe(child);
  });

  test('frame.evaluate and frame.locator interact with child frame DOM independently', async ({ page }) => {
    await page.goto('/frames');
    const child = page.frame({ name: 'child-frame' });
    expect(child).not.toBeNull();

    expect(await child!.evaluate(() => document.title)).toBe('Child Frame');
    await child!.locator('#child-btn').click();
    await expect(child!.locator('#child-btn')).toHaveText('child-clicked');
    await expect(page.locator('h1')).toHaveText('Main Frame');
  });

  test('dialog handles alert, confirm (accept & dismiss), and prompt (text & defaultValue)', async ({ page }) => {
    await page.goto('/dialogs');

    const seen: Array<{ type: string; message: string; defaultValue: string }> = [];

    page.once('dialog', async (d) => {
      seen.push({ type: d.type(), message: d.message(), defaultValue: d.defaultValue() });
      await d.accept();
    });
    await page.locator('#btn-alert').click();
    await expect(page.locator('#out')).toHaveText('alerted');

    page.once('dialog', async (d) => {
      seen.push({ type: d.type(), message: d.message(), defaultValue: d.defaultValue() });
      await d.dismiss();
    });
    await page.locator('#btn-confirm').click();
    await expect(page.locator('#out')).toHaveText('confirm:false');

    page.once('dialog', async (d) => {
      seen.push({ type: d.type(), message: d.message(), defaultValue: d.defaultValue() });
      await d.accept('custom-answer');
    });
    await page.locator('#btn-prompt').click();
    await expect(page.locator('#out')).toHaveText('prompt:custom-answer');

    expect(seen).toEqual([
      { type: 'alert', message: 'hello-alert', defaultValue: '' },
      { type: 'confirm', message: 'proceed?', defaultValue: '' },
      { type: 'prompt', message: 'enter name', defaultValue: 'default-val' },
    ]);
  });

  test('popup opened via target=_blank link emits popup event and links opener()', async ({ page }) => {
    await page.goto('/popup-opener');

    const [popup] = await Promise.all([
      page.waitForEvent('popup'),
      page.locator('#popup-link').click(),
    ]);
    try {
      await expect(popup.locator('#popup-heading')).toHaveText('Popup Arrived');
      expect(await popup.opener()).toBe(page);
    } finally {
      await popup.close();
    }
  });

  test('popup opened via window.open inherits context cookies and exposes independent DOM', async ({ context, page, baseURL }) => {
    await context.addCookies([{ name: 'shared_token', value: 'popup-ok', url: baseURL! }]);
    await page.goto('/popup-opener');

    const [popup] = await Promise.all([
      page.waitForEvent('popup'),
      page.locator('#popup-btn').click(),
    ]);
    try {
      await expect(popup.locator('#popup-heading')).toHaveText('Popup Arrived');
      await expect(popup.locator('#popup-cookie')).toContainText('shared_token=popup-ok');
      await expect(page.locator('h1')).toHaveText('Popup Opener');
    } finally {
      await popup.close();
    }
  });

  test('download event provides suggestedFilename, path, and exact file contents', async ({ page }) => {
    await page.goto('/download-page');

    const [download] = await Promise.all([
      page.waitForEvent('download'),
      page.locator('#dl-link').click(),
    ]);

    expect(download.suggestedFilename()).toBe('sample.txt');
    expect(await download.failure()).toBeNull();
    const filePath = await download.path();
    expect(filePath).toBeTruthy();
    const content = await fs.readFile(filePath!, 'utf8');
    expect(content).toBe('hello-from-conformance-download\n');
  });

  test('setInputFiles attaches in-memory payload and uploads bytes to server', async ({ page }) => {
    await page.goto('/upload-page');

    await page.locator('#file-input').setInputFiles({
      name: 'note.txt',
      mimeType: 'text/plain',
      buffer: Buffer.from('uploaded-payload-v180', 'utf8'),
    });
    await page.locator('#upload-btn').click();

    await expect(page.locator('#upload-result')).toContainText('uploaded-payload-v180');
    const parsed = JSON.parse(await page.locator('#upload-result').textContent() || '{}');
    expect(parsed).toEqual({
      filename: 'note.txt',
      bytes: 21,
      content: 'uploaded-payload-v180',
    });
  });

  test('console and pageerror events capture messages and uncaught exceptions', async ({ page }) => {
    const logs: Array<{ type: string; text: string }> = [];
    const errors: string[] = [];

    page.on('console', (msg) => logs.push({ type: msg.type(), text: msg.text() }));
    page.on('pageerror', (err) => errors.push(err.message));

    await page.goto('/');
    await page.evaluate(() => {
      console.warn('conformance-warning');
      setTimeout(() => {
        throw new Error('uncaught-conformance-error');
      }, 10);
    });

    await expect.poll(() => logs.some((m) => m.type === 'warning' && m.text.includes('conformance-warning'))).toBe(true);
    await expect.poll(() => errors.some((m) => m.includes('uncaught-conformance-error'))).toBe(true);
  });
});
