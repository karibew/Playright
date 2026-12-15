import { test, expect } from './fixtures/test';
import { ALICE, BOB } from './data/users';

test.describe('Multiple users and sessions', () => {
  test('a second user sees changes made by the first', async ({ page, browser, namespace }) => {
    test.slow(); // two browser contexts and a UI login

    const bobContext = await browser.newContext({
      storageState: { cookies: [], origins: [] },
      extraHTTPHeaders: { 'x-acme-namespace': namespace },
    });
    const bobPage = await bobContext.newPage();

    await test.step('Bob signs in', async () => {
      await bobPage.goto('/login');
      await bobPage.getByLabel('Email').fill(BOB.email);
      await bobPage.getByLabel('Password').fill(BOB.password);
      await bobPage.getByRole('button', { name: 'Sign in' }).click();
      await expect(bobPage.getByTestId('current-user')).toHaveText(BOB.name);
    });

    await test.step('Bob renames a project', async () => {
      await bobPage.goto('/projects/2');
      await bobPage.getByLabel('Project name').fill('Mobile app launch (beta)');
      await bobPage.getByRole('button', { name: 'Save changes' }).click();
      await expect(bobPage.getByRole('status')).toContainText('Project saved');
    });

    await test.step('Alice sees the new name', async () => {
      await page.goto('/dashboard');
      await expect(page.getByTestId('current-user')).toHaveText(ALICE.name);
      await expect(page.getByRole('link', { name: 'Mobile app launch (beta)' })).toBeVisible();
    });

    await bobContext.close();
  });

  test('a session cookie can be injected with addCookies', async ({ browser, playwright, baseURL, namespace }) => {
    const apiContext = await playwright.request.newContext({ baseURL, storageState: { cookies: [], origins: [] } });
    const login = await apiContext.post('/api/login', { data: { email: BOB.email, password: BOB.password } });
    expect(login.status()).toBe(200);
    const { cookies } = await apiContext.storageState();
    await apiContext.dispose();
    expect(cookies.map((c) => c.name)).toEqual(['acme_session']);

    const context = await browser.newContext({
      storageState: { cookies: [], origins: [] },
      extraHTTPHeaders: { 'x-acme-namespace': namespace },
    });
    await context.addCookies(cookies);
    const page = await context.newPage();
    await page.goto('/dashboard');

    await expect(page).toHaveURL('/dashboard');
    await expect(page.getByTestId('current-user')).toHaveText(BOB.name);
    await context.close();
  });

  test('clearing cookies signs the user out', async ({ page, context }) => {
    await page.goto('/dashboard');
    // Let the dashboard finish its API calls first: a 401 on a late fetch would make the app
    // redirect to /login by itself and race with our own navigation below.
    await expect(page.getByTestId('current-user')).toHaveText(ALICE.name);
    await expect(page.locator('.stats')).toHaveAttribute('aria-busy', 'false');
    await expect(page.getByRole('table', { name: 'Projects' }).getByRole('link')).toHaveCount(6);
    expect((await context.cookies()).map((c) => c.name)).toContain('acme_session');

    await context.clearCookies({ name: 'acme_session' });
    expect(await context.cookies()).toEqual([]);

    await page.goto('/dashboard');
    await expect(page).toHaveURL('/login?next=%2Fdashboard');
  });

  test('preferences live in localStorage per browser context', async ({ page, browser }) => {
    await page.goto('/settings');
    await page.getByRole('switch', { name: 'Weekly digest' }).click();
    expect(await page.evaluate(() => localStorage.getItem('acme:preferences'))).toContain('"weeklyDigest":true');

    const otherContext = await browser.newContext();
    const other = await otherContext.newPage();
    await other.goto('/settings');
    await expect(other.getByRole('switch', { name: 'Weekly digest' })).not.toBeChecked();
    expect(await other.evaluate(() => localStorage.length)).toBe(0);
    await otherContext.close();
  });
});
