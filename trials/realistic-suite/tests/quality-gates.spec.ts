import { expect, test } from '@crewkit/playright';

test.describe('v0.6.0 Built-in Quality Gates', () => {
  test('toPassAccessibilityAudit passes on accessible HTML and catches violations', async ({
    page,
  }) => {
    await page.setContent(`<!doctype html>
      <html lang="en">
        <head><title>Accessible Page</title></head>
        <body style="background:#ffffff;color:#111111;">
          <main>
            <h1>Checkout</h1>
            <h2>Payment</h2>
            <label for="email">Email</label>
            <input id="email" type="email" />
            <button type="submit">Pay Now</button>
            <img src="data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==" alt="Brand mark" />
          </main>
        </body>
      </html>`);

    await expect(page).toPassAccessibilityAudit();
    await expect(page.locator('main')).toPassAccessibilityAudit();

    // Inject violations: unnamed icon button, missing img alt, low contrast text
    await page.setContent(`<!doctype html>
      <html>
        <head><title></title></head>
        <body style="background:#ffffff;">
          <button><span aria-hidden="true">×</span></button>
          <img src="data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==" />
          <p style="color:#dddddd;background:#ffffff;">Low contrast</p>
        </body>
      </html>`);

    await expect(page).not.toPassAccessibilityAudit();
    let caught = '';
    try {
      await expect(page).toPassAccessibilityAudit();
    } catch (err) {
      caught = err instanceof Error ? err.message : String(err);
    }
    expect(caught).toContain('button-name');
    expect(caught).toContain('image-alt');
    expect(caught).toContain('color-contrast');
  });

  test('toPassAccessibilityAudit handles Shadow DOM roots cleanly', async ({ page }) => {
    await page.setContent(`<!doctype html>
      <html lang="en">
        <head><title>Shadow DOM A11y</title></head>
        <body style="background:#111111;color:#ffffff;">
          <main>
            <div id="host-a"></div>
            <div id="host-b"></div>
          </main>
          <script>
            for (const id of ['host-a', 'host-b']) {
              const sr = document.getElementById(id).attachShadow({ mode: 'open' });
              sr.innerHTML = '<label for="field">Name</label><input id="field" type="text" /><p style="color:#ffffff;">Readable on dark host</p>';
            }
          </script>
        </body>
      </html>`);

    // Same id="field" inside two separate shadow roots must NOT trigger duplicate-id-active,
    // and white text inherits the dark #111111 host background across the shadow boundary.
    await expect(page).toPassAccessibilityAudit();
  });

  test('toMeetPerformanceBudget passes reasonable budgets and fails tight budgets', async ({
    page,
  }) => {
    await page.goto('/');

    await expect(page).toMeetPerformanceBudget({
      lcpMs: 10_000,
      cls: 0.5,
      totalTransferBytes: 5_000_000,
      requestCount: 50,
    });

    await expect(page).not.toMeetPerformanceBudget({
      requestCount: 0,
    });
  });

  test('toPassSecurityAudit handles opaque origins and catches unsafe links & secrets', async ({
    page,
  }) => {
    // Opaque data: origin must not throw SecurityError on localStorage/sessionStorage
    await page.goto('data:text/html,<html lang="en"><head><title>Safe</title></head><body><main><a href="https://example.com" target="_blank" rel="noreferrer">Safe Link</a></main></body></html>');
    await expect(page).toPassSecurityAudit({ failOnSeverity: 'medium' });

    // Unsafe target="_blank" without noopener/noreferrer
    await page.goto('data:text/html,<html lang="en"><head><title>Unsafe</title></head><body><main><a href="https://example.com" target="_blank">Unsafe Link</a></main></body></html>');
    await expect(page).not.toPassSecurityAudit({ failOnSeverity: 'medium' });
  });
});
