import { test, expect } from './fixtures/test';
import { ALICE } from './data/users';

// These tests start without the shared signed-in state.
test.use({ storageState: { cookies: [], origins: [] } });

test.describe('Login', () => {
  test('redirects anonymous visitors to the login page', async ({ page }) => {
    await page.goto('/dashboard');
    await expect(page).toHaveURL('/login?next=%2Fdashboard');
    await expect(page).toHaveTitle(/Sign in/);
    await expect(page.getByRole('heading', { name: 'Sign in to Acme Tasks', level: 1 })).toBeVisible();
  });

  test('exposes an accessible form', async ({ page }) => {
    await page.goto('/login');
    await expect(page.getByRole('main')).toMatchAriaSnapshot(`
      - heading "Sign in to Acme Tasks" [level=1]
      - form "Account details":
        - heading "Account details" [level=2]
        - text: Email
        - textbox "Email"
        - text: Password
        - textbox "Password"
        - checkbox "Remember me"
        - text: Remember me
        - button "Sign in"
      - paragraph:
        - link "Trouble signing in?"
    `);
  });

  test.describe('client-side validation', () => {
    const cases = [
      { title: 'requires an email', email: '', password: 'whatever', field: 'Email', message: 'Email is required' },
      { title: 'rejects a malformed email', email: 'alice@acme', password: 'whatever', field: 'Email', message: 'Enter a valid email address' },
      { title: 'requires a password', email: ALICE.email, password: '', field: 'Password', message: 'Password is required' },
    ];

    for (const { title, email, password, field, message } of cases) {
      test(title, async ({ page }) => {
        let loginCalls = 0;
        page.on('request', (req) => {
          if (req.url().endsWith('/api/login')) loginCalls++;
        });
        await page.goto('/login');
        await page.getByLabel('Email').fill(email);
        await page.getByLabel('Password').fill(password);
        await page.getByRole('button', { name: 'Sign in' }).click();

        const input = page.getByLabel(field, { exact: true });
        await expect(input).toHaveAttribute('aria-invalid', 'true');
        await expect(input).toHaveAccessibleDescription(message);
        await expect(input).toBeFocused();
        expect(loginCalls, 'invalid forms must not reach the server').toBe(0);
      });
    }
  });

  test('shows an alert for a wrong password', async ({ page }) => {
    await page.goto('/login');
    await page.getByLabel('Email').fill(ALICE.email);
    await page.getByLabel('Password').fill('not-the-password');

    const responsePromise = page.waitForResponse((res) => res.url().endsWith('/api/login'));
    await page.getByLabel('Password').press('Enter');
    const response = await responsePromise;
    expect(response.status()).toBe(401);

    await expect(page.getByRole('alert')).toHaveText('Invalid email or password');
    await expect(page.getByLabel('Password')).toBeEmpty();
    await expect(page.getByLabel('Password')).toBeFocused();
    await expect(page).toHaveURL(/\/login$/);
  });

  for (const remember of [false, true]) {
    test(`sets a ${remember ? 'persistent' : 'session'} HttpOnly cookie when "Remember me" is ${remember ? 'on' : 'off'}`, async ({ page, context }) => {
      await page.goto('/login');
      await page.getByLabel('Email').pressSequentially(ALICE.email);
      await page.getByLabel('Password').fill(ALICE.password);
      const rememberMe = page.getByRole('checkbox', { name: 'Remember me' });
      await rememberMe.setChecked(remember);
      await expect(rememberMe).toBeChecked({ checked: remember });
      await page.getByRole('button', { name: 'Sign in' }).click();
      await expect(page).toHaveURL('/dashboard');

      const [cookie] = await context.cookies();
      expect(cookie).toMatchObject({ name: 'acme_session', httpOnly: true, sameSite: 'Lax', path: '/' });
      if (remember) {
        const twentyNineDays = 29 * 24 * 60 * 60;
        expect(cookie.expires).toBeGreaterThan(Date.now() / 1000 + twentyNineDays);
      } else {
        expect(cookie.expires).toBe(-1);
      }
      // HttpOnly cookies are invisible to page scripts.
      expect(await page.evaluate(() => document.cookie)).not.toContain('acme_session');
    });
  }

  test('returns to the page that was requested before signing in', async ({ page }) => {
    await page.goto('/settings');
    await expect(page).toHaveURL(/next=%2Fsettings/);

    await page.getByLabel('Email').fill(ALICE.email);
    await page.getByLabel('Password').fill(ALICE.password);
    await page.getByRole('checkbox', { name: 'Remember me' }).check();
    await page.getByRole('checkbox', { name: 'Remember me' }).uncheck();
    await page.getByRole('button', { name: 'Sign in' }).click();

    await expect(page).toHaveURL('/settings');
    await expect(page.getByRole('heading', { name: 'Settings', level: 1 })).toBeVisible();
  });

  test('signs out from the account menu', async ({ page }) => {
    // page.request shares the cookie jar with the page, so this signs the browser in.
    const login = await page.request.post('/api/login', { data: { email: ALICE.email, password: ALICE.password } });
    expect(login.ok()).toBeTruthy();

    await page.goto('/dashboard');
    await page.getByRole('button', { name: ALICE.name }).click();
    await page.getByRole('menuitem', { name: 'Sign out' }).click();

    await expect(page).toHaveURL('/login?signedOut=1');
    await expect(page.getByRole('status')).toHaveText('You have been signed out.');

    await page.goto('/dashboard');
    await expect(page).toHaveURL(/\/login\?next=/);
  });
});
