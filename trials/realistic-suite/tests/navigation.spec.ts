import { test, expect } from './fixtures/test';
import { ALICE } from './data/users';

test.describe('Navigation', () => {
  test.beforeEach(async ({ page }) => {
    await page.goto('/dashboard');
  });

  test('opens the help center in a new tab', async ({ page }) => {
    const popupPromise = page.waitForEvent('popup');
    await page.getByRole('navigation', { name: 'Primary' }).getByRole('link', { name: 'Help', exact: true }).click();
    const help = await popupPromise;
    await help.waitForLoadState();

    await expect(help).toHaveURL('/help');
    await expect(help).toHaveTitle('Help center · Acme Tasks');
    await expect(page, 'the original tab stays on the dashboard').toHaveURL('/dashboard');

    await test.step('expand an FAQ entry', async () => {
      const question = help.getByRole('button', { name: 'Can I export my projects?' });
      await expect(question).toHaveAttribute('aria-expanded', 'false');
      await question.click();
      await expect(help.getByRole('button', { expanded: true })).toHaveText('Can I export my projects?');
      await expect(help.getByRole('region', { name: 'Can I export my projects?' })).toContainText('Export CSV');
      await expect(help.getByRole('button', { expanded: false })).toHaveCount(2);
    });
    await help.close();
  });

  test('opens the help center from the account menu', async ({ page, context }) => {
    await page.getByRole('button', { name: ALICE.name }).click();
    const pagePromise = context.waitForEvent('page');
    await page.getByRole('menuitem', { name: 'Help center' }).click();
    const help = await pagePromise;

    await expect(help.getByRole('heading', { level: 1 })).toHaveText('Help center');
    expect(context.pages()).toHaveLength(2);
  });

  test('reveals the Workspace submenu on hover', async ({ page }) => {
    const filesLink = page.getByRole('link', { name: 'Files' });
    await expect(filesLink).toBeHidden();

    await page.getByRole('button', { name: 'Workspace' }).hover();
    await expect(filesLink).toBeVisible();
    await filesLink.click();

    await expect(page).toHaveURL('/files');
    await page.getByRole('button', { name: 'Workspace' }).hover();
    await expect(page.getByRole('link', { name: 'Files' })).toHaveAttribute('aria-current', 'page');
  });

  test('drives the account menu with the keyboard', async ({ page }) => {
    const button = page.getByRole('button', { name: ALICE.name });
    const menu = page.getByRole('menu');
    await expect(button).toHaveAttribute('aria-haspopup', 'menu');

    await button.focus();
    await page.keyboard.press('ArrowDown');
    await expect(menu).toBeVisible();
    await expect(button).toHaveAttribute('aria-expanded', 'true');
    await expect(page.getByRole('menuitem', { name: 'Preferences' })).toBeFocused();

    await page.keyboard.press('ArrowDown');
    await expect(page.getByRole('menuitem', { name: 'Help center' })).toBeFocused();
    await page.keyboard.press('End');
    await expect(page.getByRole('menuitem', { name: 'Sign out' })).toBeFocused();
    await page.keyboard.press('ArrowDown');
    await expect(page.getByRole('menuitem', { name: 'Preferences' })).toBeFocused();

    await page.keyboard.press('Escape');
    await expect(menu).toBeHidden();
    await expect(button).toBeFocused();
  });

  test('closes the account menu on an outside click', async ({ page }) => {
    await page.getByRole('button', { name: ALICE.name }).click();
    await expect(page.getByRole('menu')).toBeVisible();

    const heading = await page.getByRole('heading', { name: 'Dashboard' }).boundingBox();
    expect(heading).not.toBeNull();
    await page.mouse.move(heading!.x + 5, heading!.y + 5);
    await page.mouse.down();
    await page.mouse.up();
    await expect(page.getByRole('menu')).toBeHidden();
  });

  test('offers a skip link as the first tab stop', async ({ page, browserName }) => {
    // WebKit follows the macOS default where Tab skips links unless "Press Tab to highlight each item" is on.
    test.skip(browserName === 'webkit', 'WebKit does not tab to links by default');
    await page.keyboard.press('Tab');
    const skip = page.getByRole('link', { name: 'Skip to main content' });
    await expect(skip).toBeFocused();
    await page.keyboard.press('Enter');
    await expect(page).toHaveURL('/dashboard#main-content');
  });

  test('shows the build number in the footer', async ({ page }) => {
    const footer = page.getByRole('contentinfo');
    await footer.scrollIntoViewIfNeeded();
    await expect(footer).toBeInViewport();
    await expect(footer.getByTestId('build-id')).toHaveText(/^\d{4}\.\d{1,2}$/);
  });
});

test.describe('Navigation on a small screen', () => {
  test.use({ viewport: { width: 375, height: 740 }, locale: 'fr-FR', timezoneId: 'Europe/Paris', colorScheme: 'dark' });

  test('collapses the primary navigation behind a menu button', async ({ page }) => {
    await page.goto('/dashboard');
    const toggle = page.getByRole('button', { name: 'Menu' });
    const dashboardLink = page.getByRole('navigation', { name: 'Primary' }).getByRole('link', { name: 'Dashboard' });

    await expect(toggle).toBeVisible();
    await expect(dashboardLink).toBeHidden();
    await toggle.click();
    await expect(toggle).toHaveAttribute('aria-expanded', 'true');
    await expect(dashboardLink).toBeVisible();
    await expect(page.locator('body')).toHaveCSS('background-color', 'rgb(15, 23, 42)');
  });

  test('formats the date widget for the French locale', async ({ page }) => {
    await page.clock.setFixedTime(new Date('2026-03-15T07:30:00Z'));
    await page.goto('/dashboard');

    const widget = page.getByTestId('today-widget');
    await expect(widget).toContainText('Good morning');
    await expect(widget.locator('time')).toHaveText('dimanche 15 mars 2026');
    await expect(widget.locator('time')).toHaveAttribute('datetime', '2026-03-15');
    expect(await page.evaluate(() => navigator.language)).toBe('fr-FR');
  });
});
