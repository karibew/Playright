import fs from 'node:fs/promises';
import path from 'node:path';
import { test, expect } from './fixtures/test';

const dataDir = path.join(__dirname, 'data');

test.describe('Files', () => {
  test.beforeEach(async ({ page }) => {
    await page.goto('/files');
    await expect(page.getByRole('heading', { name: 'Files', level: 1 })).toBeVisible();
  });

  test.afterEach(async ({ page }, testInfo) => {
    if (testInfo.status !== testInfo.expectedStatus) {
      await testInfo.attach('files-page', { body: await page.content(), contentType: 'text/html' });
    }
  });

  test('uploads several files from disk', async ({ page }) => {
    await expect(page.getByText('No files uploaded yet.')).toBeVisible();

    await page.getByLabel('Attachments').setInputFiles([
      path.join(dataDir, 'meeting-notes.txt'),
      path.join(dataDir, 'release-plan.md'),
    ]);
    await expect(page.getByLabel('Attachments')).toHaveAccessibleDescription('Selected: meeting-notes.txt, release-plan.md');

    const uploadResponse = page.waitForResponse((res) => res.url().endsWith('/api/files') && res.request().method() === 'POST');
    await page.getByRole('button', { name: 'Upload' }).click();
    expect((await uploadResponse).status()).toBe(201);

    const files = page.getByRole('listbox', { name: 'Uploaded files' }).getByRole('option');
    await expect(files.locator('.file-name')).toHaveText(['meeting-notes.txt', 'release-plan.md']);
    await expect(page.getByText('No files uploaded yet.')).toBeHidden();
    await expect(page.getByRole('status')).toContainText('2 files uploaded');
  });

  test('uploads a file built in memory', async ({ page }) => {
    await page.getByLabel('Attachments').setInputFiles({
      name: 'budget.csv',
      mimeType: 'text/csv',
      buffer: Buffer.from('item,amount\nlaptops,1200\n'),
    });
    await page.getByRole('button', { name: 'Upload' }).click();

    const option = page.getByRole('option', { name: /budget\.csv/ });
    await expect(option).toBeVisible();
    await expect(option.locator('.file-size')).toHaveText('25 B');
  });

  test('clearing the selection disables the upload button', async ({ page }) => {
    const input = page.getByLabel('Attachments');
    const upload = page.getByRole('button', { name: 'Upload' });
    await expect(upload).toBeDisabled();

    await input.setInputFiles(path.join(dataDir, 'meeting-notes.txt'));
    await expect(upload).toBeEnabled();
    await expect(page.locator('#selection-summary')).toHaveText('Selected: meeting-notes.txt');

    await input.setInputFiles([]);
    await expect(upload).toBeDisabled();
    await expect(page.locator('#selection-summary')).toHaveText('No files selected');
  });

  test('selects several files with a modifier click and deletes them', async ({ page, api }) => {
    await api.uploadFiles([
      { name: 'alpha.txt', mimeType: 'text/plain', content: 'a' },
      { name: 'beta.txt', mimeType: 'text/plain', content: 'bb' },
      { name: 'gamma.txt', mimeType: 'text/plain', content: 'ccc' },
    ]);
    await page.reload();

    const options = page.getByRole('option');
    await expect(options).toHaveCount(3);
    await options.filter({ hasText: 'alpha.txt' }).click();
    await options.filter({ hasText: 'gamma.txt' }).click({ modifiers: ['ControlOrMeta'] });

    await expect(page.getByRole('option', { selected: true })).toHaveCount(2);
    await expect(options.filter({ hasText: 'beta.txt' })).toHaveAttribute('aria-selected', 'false');

    await page.getByRole('button', { name: 'Delete selected (2)' }).click();
    await expect(options).toHaveCount(1);
    await expect(options).toContainText('beta.txt');
    await expect(page.getByRole('button', { name: 'Delete selected' })).toBeDisabled();
  });

  test(
    'exports all projects as a CSV download',
    { annotation: { type: 'issue', description: 'ACME-148: export must include open task counts' } },
    async ({ page, api }, testInfo) => {
      await api.createProject({ name: 'Quarterly "Big Rock" goals', owner: 'Bob Chen' });

      const downloadPromise = page.waitForEvent('download');
      await page.getByRole('link', { name: 'Export CSV' }).click();
      const download = await downloadPromise;

      expect(download.suggestedFilename()).toBe('acme-projects.csv');
      const target = testInfo.outputPath(download.suggestedFilename());
      await download.saveAs(target);

      const lines = (await fs.readFile(target, 'utf8')).trim().split('\n');
      expect(lines[0]).toBe('id,name,owner,status,priority,due,open_tasks');
      expect(lines).toHaveLength(8);
      expect(lines).toContain('1,Website redesign,Alice Martin,active,high,2026-02-14,2');
      expect(lines.at(-1)).toBe('7,"Quarterly ""Big Rock"" goals",Bob Chen,planned,medium,,0');
      await testInfo.attach('export', { path: target, contentType: 'text/csv' });
    },
  );
});
