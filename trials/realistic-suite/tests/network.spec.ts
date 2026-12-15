import { test, expect } from './fixtures/test';

test.describe('Network control', () => {
  test('renders statistics from a mocked response', async ({ page, dashboardPage }) => {
    await page.route('**/api/stats', (route) =>
      route.fulfill({
        json: { openTasks: 42, completedTasks: 7, activeProjects: 12, sprint: { name: 'Sprint 99', endsOn: '2026-01-01' } },
      }),
    );
    await dashboardPage.goto();
    await expect(dashboardPage.stat('stat-open')).toHaveText('42');
    await expect(dashboardPage.stat('stat-completed')).toHaveText('7');
    await expect(dashboardPage.stat('stat-active')).toHaveText('12');
  });

  test('shows an error banner when offline, then recovers after unroute', async ({ page, dashboardPage }) => {
    const offline = (route: import('@playwright/test').Route) => route.abort('internetdisconnected');
    await page.route('**/api/stats', offline);

    const consoleErrors: string[] = [];
    page.on('console', (msg) => {
      if (msg.type() === 'error') consoleErrors.push(msg.text());
    });

    await dashboardPage.goto();
    await expect(dashboardPage.statsError).toBeVisible();
    await expect(dashboardPage.stat('stat-open')).toHaveText('–');
    expect(consoleErrors.some((text) => text.includes('[acme] failed to load stats'))).toBe(true);

    await page.unroute('**/api/stats', offline);
    await dashboardPage.statsError.getByRole('button', { name: 'Retry' }).click();
    await expect(dashboardPage.statsError).toBeHidden();
    await expect(dashboardPage.stat('stat-open')).toHaveText('8');
  });

  test('forwards requests with an extra header', async ({ page, dashboardPage }) => {
    await page.route('**/api/projects', async (route) => {
      await route.continue({ headers: { ...route.request().headers(), 'x-request-id': 'e2e-trace-123' } });
    });

    const responsePromise = page.waitForResponse((res) => res.url().endsWith('/api/projects') && res.ok());
    await dashboardPage.goto();
    const response = await responsePromise;
    expect(response.headers()['x-request-id']).toBe('e2e-trace-123');
    expect(await response.headerValue('content-type')).toContain('application/json');
    await expect(dashboardPage.rows).toHaveCount(6);
  });

  test('patches a real response with route.fetch', async ({ page, dashboardPage }) => {
    await page.route('**/api/projects', async (route) => {
      const response = await route.fetch();
      const projects = await response.json();
      projects.push({
        id: 999,
        name: 'Injected by the test',
        owner: 'QA Bot',
        status: 'planned',
        priority: 'low',
        due: '2027-01-01',
        taskCount: 0,
        openTaskCount: 0,
      });
      await route.fulfill({ response, json: projects });
    });

    await dashboardPage.goto();
    await expect(dashboardPage.rows).toHaveCount(7);
    await expect(dashboardPage.row('Injected by the test')).toContainText('QA Bot');
    await expect(dashboardPage.row('Website redesign')).toBeVisible();
  });

  test('mocks the current user for every page in the context', async ({ context, page }) => {
    await context.route('**/api/me', (route) =>
      route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ id: 'u9', name: 'Mocked Reviewer' }) }),
    );

    await page.goto('/dashboard');
    await expect(page.getByTestId('current-user')).toHaveText('Mocked Reviewer');

    const second = await context.newPage();
    await second.goto('/settings');
    await expect(second.getByTestId('current-user')).toHaveText('Mocked Reviewer');
    await second.close();
  });

  test('sends the data namespace header with every API call', async ({ page, namespace }) => {
    const requestPromise = page.waitForRequest('**/api/stats');
    await page.goto('/dashboard');
    const request = await requestPromise;
    expect(await request.headerValue('x-acme-namespace')).toBe(namespace);
    expect(request.method()).toBe('GET');
    const response = await request.response();
    expect(response?.status()).toBe(200);
    expect(await response?.json()).toMatchObject({ openTasks: expect.any(Number), sprint: { name: 'Sprint 42' } });
  });
});
