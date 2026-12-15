import { test, expect } from './fixtures/test';

test.describe('Dashboard', () => {
  test.beforeEach(async ({ dashboardPage }) => {
    await dashboardPage.goto();
  });

  test('shows statistics for the workspace', { tag: '@smoke' }, async ({ dashboardPage, page }) => {
    await expect(page).toHaveTitle('Dashboard · Acme Tasks');
    await expect(page.getByRole('main')).toHaveId('main-content');
    // Soft assertions: report every wrong figure at once instead of stopping at the first.
    await expect.soft(dashboardPage.stat('stat-open'), 'open tasks').toHaveText('8');
    await expect.soft(dashboardPage.stat('stat-completed'), 'completed tasks').toHaveText('5');
    await expect.soft(dashboardPage.stat('stat-active'), 'active projects').toHaveText('3');
    await expect(page.locator('.stats')).toHaveAttribute('aria-busy', 'false');
  });

  test('lists every seeded project in seed order', async ({ dashboardPage, seed }) => {
    await expect(dashboardPage.rows).toHaveCount(seed.projects.length);
    await expect(dashboardPage.rows.getByRole('link')).toHaveText(seed.projects.map((p) => p.name));
    await expect(dashboardPage.resultCount).toHaveText(`${seed.projects.length} projects`);
    await expect(dashboardPage.rows.first()).toContainText('Website redesign');
    await expect(dashboardPage.rows.last()).toContainText('Accessibility audit');
    await expect(dashboardPage.rows.nth(2).getByRole('cell').nth(2)).toHaveText('On hold');
  });

  const sortCases = [
    { column: 'Name', ascendingFirst: 'Accessibility audit', descendingFirst: 'Website redesign' },
    { column: 'Due', ascendingFirst: 'Data warehouse', descendingFirst: 'Mobile app launch' },
    { column: 'Open tasks', ascendingFirst: 'Data warehouse', descendingFirst: 'Website redesign' },
  ];
  for (const { column, ascendingFirst, descendingFirst } of sortCases) {
    test(`sorts projects by ${column}`, async ({ dashboardPage }) => {
      const header = dashboardPage.columnHeader(column);
      await expect(header).toHaveAttribute('aria-sort', 'none');

      await dashboardPage.sortBy(column);
      await expect(header).toHaveAttribute('aria-sort', 'ascending');
      expect((await dashboardPage.projectNames())[0]).toBe(ascendingFirst);

      await dashboardPage.sortBy(column);
      await expect(header).toHaveAttribute('aria-sort', 'descending');
      const names = await dashboardPage.projectNames();
      expect(names[0], `first row after sorting ${column} descending`).toBe(descendingFirst);
      expect(names).toHaveLength(6);
    });
  }

  test('filters projects as the user types', async ({ dashboardPage, page }) => {
    await expect(dashboardPage.searchBox).toBeEmpty();
    await expect(dashboardPage.searchBox).toHaveAttribute('placeholder', 'Filter by name or owner');
    await expect(dashboardPage.searchBox).toHaveAccessibleDescription('Results update as you type.');

    await page.getByPlaceholder('Filter by name or owner').pressSequentially('ali');
    await expect(dashboardPage.rows.getByRole('link')).toHaveText(['Website redesign', 'Billing migration']);
    await expect(dashboardPage.resultCount).toHaveText('2 projects');

    await dashboardPage.searchBox.clear();
    await expect(dashboardPage.rows).toHaveCount(6);

    await dashboardPage.searchBox.fill('warehouse');
    await expect(dashboardPage.resultCount).toHaveText('1 project');

    await dashboardPage.searchBox.fill('no such project');
    await expect(dashboardPage.emptyState).toBeVisible();
    await expect(dashboardPage.rows).toHaveCount(0);
  });

  test('narrows rows with locator filters', async ({ dashboardPage, page }) => {
    const activeBadge = page.locator('.badge', { hasText: 'Active' });
    await expect(dashboardPage.rows.filter({ hasText: 'Alice Martin' })).toHaveCount(2);
    await expect(dashboardPage.rows.filter({ hasText: 'Alice Martin' }).filter({ has: activeBadge })).toHaveText(/Website redesign/);
    await expect(dashboardPage.rows.filter({ hasNot: activeBadge })).toHaveCount(3);
    await expect(dashboardPage.rows.filter({ hasNotText: 'Bob Chen' })).toHaveCount(4);
    await expect(dashboardPage.rows.filter({ hasText: /Carla Diaz/ }).getByRole('link')).toHaveText([
      'Customer onboarding',
      'Accessibility audit',
    ]);
  });

  test('opens a project from the table', async ({ dashboardPage, page }) => {
    await dashboardPage.row('Billing migration').getByRole('link').click();
    await expect(page).toHaveURL('/projects/3');
    await expect(page.getByRole('heading', { level: 1 })).toHaveText('Billing migration');
  });

  test('switches between team tabs with mouse and keyboard', async ({ page }) => {
    const overview = page.getByRole('tab', { name: 'Overview' });
    await expect(overview).toHaveAttribute('aria-selected', 'true');
    await expect(page.getByRole('tabpanel')).toHaveText(/Three teams share this workspace/);

    await page.getByRole('tab', { name: 'Activity' }).click();
    await expect(page.getByRole('tab', { selected: true })).toHaveText('Activity');
    await expect(page.getByRole('tabpanel', { name: 'Activity' }).getByRole('listitem')).toHaveCount(3);

    await page.keyboard.press('ArrowRight');
    const members = page.getByRole('tab', { name: 'Members' });
    await expect(members).toBeFocused();
    await expect(members).toHaveAttribute('aria-selected', 'true');
    await expect(page.getByRole('tabpanel', { name: 'Members' })).toContainText(['Bob Chen']);
    await expect(page.getByRole('tabpanel', { name: 'Activity' })).toBeHidden();

    await expect(page.getByRole('tablist', { name: 'Team views' })).toMatchAriaSnapshot(`
      - tablist "Team views":
        - tab "Overview" [selected=false]
        - tab "Activity" [selected=false]
        - tab "Members" [selected]
    `);
  });

  test('marks a project as done from the row context menu', async ({ dashboardPage, page, api }) => {
    const row = dashboardPage.row('Customer onboarding');
    await row.click({ button: 'right' });

    const menu = page.getByRole('menu', { name: 'Project actions' });
    await expect(menu).toBeVisible();
    await expect(menu.getByRole('menuitem')).toHaveText(['Open project', 'Copy link', 'Mark as done']);
    await expect(menu.getByRole('menuitem').first()).toBeFocused();

    await menu.getByRole('menuitem', { name: 'Mark as done' }).click();
    await expect(menu).toBeHidden();
    await expect(row.locator('.badge')).toHaveText('Done');
    await expect(page.getByRole('status')).toContainText('Project marked as done');

    await expect.poll(async () => (await api.getProject(4)).status, { message: 'server-side status' }).toBe('done');
  });

  test('copies a project link to the clipboard', async ({ dashboardPage, page, context, browserName, baseURL }) => {
    test.skip(browserName !== 'chromium', 'Clipboard permissions can only be granted in Chromium');
    await context.grantPermissions(['clipboard-read', 'clipboard-write']);

    await dashboardPage.row('Website redesign').click({ button: 'right' });
    await page.getByRole('menuitem', { name: 'Copy link' }).click();
    await expect(page.getByRole('status')).toContainText('Link copied to clipboard');

    const clipboard = await page.evaluate(() => navigator.clipboard.readText());
    expect(clipboard).toBe(`${baseURL}/projects/1`);
  });

  test('logs a readiness message to the console', async ({ page }) => {
    const messages: string[] = [];
    page.on('console', (msg) => {
      if (msg.type() === 'info') messages.push(msg.text());
    });
    await page.reload();
    await expect.poll(() => messages).toContain('[acme] dashboard ready: 6 projects');
  });

  test('shows projects created through the API', async ({ dashboardPage, api, page }) => {
    await expect(dashboardPage.rows).toHaveCount(6);
    await api.createProject({ name: 'Partner portal', owner: 'Bob Chen', status: 'active', due: '2026-06-30' });

    // The table only loads on navigation; keep reloading until the new row shows up.
    await expect(async () => {
      await page.reload();
      await expect(dashboardPage.row('Partner portal')).toBeVisible({ timeout: 1_000 });
    }).toPass({ timeout: 10_000 });
    await expect(dashboardPage.stat('stat-active')).toHaveText('4');
  });
});
