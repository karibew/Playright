import { test, expect } from './fixtures/test';

test.describe('Reports (iframes)', () => {
  test.beforeEach(async ({ page }) => {
    await page.goto('/reports');
    await expect(page.getByRole('heading', { name: 'Reports', level: 1 })).toBeVisible();
  });

  test('generates a report from the embedded builder', async ({ page }) => {
    const builder = page.frameLocator('iframe[title="Report builder"]');
    await builder.getByLabel('Report name').fill('Q1 status');
    await builder.getByLabel('Period').selectOption('30d');
    await builder.getByRole('checkbox', { name: 'Include archived projects' }).check();
    await builder.getByRole('button', { name: 'Generate report' }).click();

    await expect(builder.getByRole('status')).toHaveText(
      'Report “Q1 status” generated for the last 30 days, including archived projects.',
    );
  });

  test('reads the chart legend through contentFrame()', async ({ page }) => {
    const builder = page.getByTitle('Report builder').contentFrame();
    const legend = builder.getByRole('list', { name: 'Chart legend' });
    await expect(legend.getByRole('listitem')).toHaveText(['Completed', 'Open']);
    await expect(builder.getByPlaceholder('e.g. Weekly status')).toBeEmpty();
    await expect(legend.locator('.swatch').first()).toHaveCSS('background-color', 'rgb(22, 163, 74)');
  });

  test('reaches the chart in the nested iframe', async ({ page }) => {
    const chart = page
      .frameLocator('iframe[title="Report builder"]')
      .frameLocator('iframe[title="Chart preview"]');

    await expect(chart.getByRole('img', { name: 'Tasks by status: 5 completed, 8 open' })).toBeVisible();
    await expect(chart.getByTestId('bar-open')).toHaveAttribute('aria-label', 'Open: 8');

    const highlight = chart.getByLabel('Highlight open tasks');
    await highlight.check();
    await expect(chart.getByTestId('bar-open')).toHaveClass('highlighted');
  });

  test('exposes the frame tree through the Frame API', async ({ page }) => {
    await expect.poll(() => page.frames().length, { message: 'main frame + builder + chart' }).toBe(3);

    const chartFrame = page.frame({ url: /\/reports\/chart$/ });
    expect(chartFrame, 'chart frame should be attached').not.toBeNull();
    expect(chartFrame!.parentFrame()?.url()).toMatch(/\/reports\/frame$/);
    expect(chartFrame!.parentFrame()?.parentFrame()).toBe(page.mainFrame());

    const caption = await chartFrame!.locator('figcaption').textContent();
    expect(caption).toContain('Tasks by status');
    expect(await page.frame({ name: 'report-builder' })?.title()).toBe('Report builder');
  });
});
