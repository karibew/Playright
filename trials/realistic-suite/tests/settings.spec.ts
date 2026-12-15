import { test, expect } from './fixtures/test';

const readPreferences = (page: import('@playwright/test').Page) =>
  page.evaluate(() => JSON.parse(localStorage.getItem('acme:preferences') ?? '{}'));

test.describe('Settings', () => {
  test.beforeEach(async ({ page }) => {
    await page.goto('/settings');
    await expect(page.getByRole('heading', { name: 'Settings', level: 1 })).toBeVisible();
  });

  test.describe('notifications', () => {
    test('toggles switches and persists them in localStorage', async ({ page }) => {
      const email = page.getByRole('switch', { name: 'Email notifications' });
      const digest = page.getByRole('switch', { name: 'Weekly digest' });
      await expect(email).toBeChecked();
      await expect(digest).not.toBeChecked();
      await expect(digest).toHaveAccessibleDescription('A summary of your projects, every Monday.');

      await digest.click();
      await email.click();
      await expect(digest).toHaveAttribute('aria-checked', 'true');
      await expect(page.getByRole('switch', { checked: true })).toHaveCount(1);
      expect(await readPreferences(page)).toMatchObject({ weeklyDigest: true, emailNotifications: false });

      await page.reload();
      await expect(page.getByRole('switch', { name: 'Weekly digest' })).toBeChecked();
      await expect(page.getByRole('switch', { name: 'Email notifications' })).not.toBeChecked();
    });

    test('keeps desktop alerts disabled on this plan', async ({ page }) => {
      const desktop = page.getByRole('switch', { name: 'Desktop alerts' });
      await expect(desktop).toBeDisabled();
      await expect(desktop).toHaveAccessibleName('Desktop alerts');
      await expect(desktop).toHaveAccessibleDescription(/not available on this plan/);
    });
  });

  test.describe('appearance', () => {
    test('toggles compact mode', async ({ page }) => {
      await page.getByRole('button', { name: 'Compact mode', pressed: false }).click();
      await expect(page.getByRole('button', { name: 'Compact mode', pressed: true })).toBeVisible();
      await expect(page.locator('body')).toHaveClass(/\bcompact\b/);
      await expect(page.locator('body')).toHaveCSS('font-size', '14px');
    });

    test('"Match system" follows the emulated color scheme', async ({ page }) => {
      await expect(page.getByRole('radio', { name: 'Match system' })).toBeChecked();
      const body = page.locator('body');

      await page.emulateMedia({ colorScheme: 'dark' });
      await expect(body).toHaveCSS('background-color', 'rgb(15, 23, 42)');

      await page.emulateMedia({ colorScheme: 'light' });
      await expect(body).toHaveCSS('background-color', 'rgb(255, 255, 255)');
    });

    test('an explicit theme overrides the system preference', async ({ page }) => {
      await page.emulateMedia({ colorScheme: 'light' });
      await page.getByRole('radio', { name: 'Dark' }).check();
      await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark');
      await expect(page.getByTestId('theme-preview')).toHaveCSS('color', 'rgb(226, 232, 240)');
      expect(await readPreferences(page)).toEqual(expect.objectContaining({ theme: 'dark' }));
    });
  });

  test.describe('reset preferences dialog', () => {
    test.beforeEach(async ({ page }) => {
      await page.getByRole('switch', { name: 'Weekly digest' }).click();
      await expect(page.getByRole('switch', { name: 'Weekly digest' })).toBeChecked();
    });

    test('cancelling keeps the current preferences', async ({ page }) => {
      // A closed <dialog> is in the DOM but not in the accessibility tree.
      await expect(page.locator('dialog#reset-dialog')).toBeAttached();
      await expect(page.locator('dialog#reset-dialog')).toBeHidden();
      const dialog = page.getByRole('dialog', { name: 'Reset preferences?' });

      await page.getByRole('button', { name: 'Reset preferences' }).click();
      await expect(dialog).toBeVisible();
      await expect(dialog).toHaveAccessibleDescription('Notification and appearance settings will return to their defaults.');
      await dialog.getByRole('button', { name: 'Cancel' }).click();

      await expect(dialog).toBeHidden();
      await expect(page.getByRole('switch', { name: 'Weekly digest' })).toBeChecked();
    });

    test('confirming restores the defaults', async ({ page }) => {
      await page.getByRole('button', { name: 'Reset preferences' }).click();
      await page.getByRole('dialog').getByRole('button', { name: 'Reset', exact: true }).click();

      await expect(page.getByRole('switch', { name: 'Weekly digest' })).not.toBeChecked();
      await expect(page.getByRole('status').filter({ hasText: 'Preferences reset' })).toBeVisible();
      expect(await readPreferences(page)).toEqual({ emailNotifications: true, weeklyDigest: false, theme: 'system', compact: false });
    });
  });

  test.describe('delete account', () => {
    test('dismissing the confirmation keeps the account', async ({ page }) => {
      let requested = false;
      page.on('request', (req) => {
        if (req.url().endsWith('/api/account')) requested = true;
      });
      page.once('dialog', async (dialog) => {
        expect(dialog.type()).toBe('confirm');
        expect(dialog.message()).toBe('Delete your account? This cannot be undone.');
        await dialog.dismiss();
      });

      await page.getByRole('button', { name: 'Delete account' }).click();
      await expect(page.locator('#account-status')).toHaveText('Account deletion cancelled.');
      expect(requested).toBe(false);
    });

    test('accepting the confirmation schedules the deletion', async ({ page }) => {
      page.once('dialog', (dialog) => dialog.accept());
      const responsePromise = page.waitForResponse('**/api/account');

      await page.getByRole('button', { name: 'Delete account' }).click();
      const response = await responsePromise;
      expect(response.request().method()).toBe('DELETE');
      expect(response.status()).toBe(202);
      expect(await response.json()).toEqual({ status: 'scheduled' });
      await expect(page.locator('#account-status')).toHaveText('Your account is scheduled for deletion.');
    });
  });
});
