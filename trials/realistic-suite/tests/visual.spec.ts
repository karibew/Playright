import { test, expect } from './fixtures/test';

test.describe('Visual', () => {
  test('brand logo matches the baseline', async ({ page }) => {
    await page.goto('/dashboard');
    const logo = page.getByRole('img', { name: 'Acme Tasks logo' });
    await expect(logo).toBeVisible();
    await expect(logo).toHaveScreenshot('brand-logo.png');
  });
});
