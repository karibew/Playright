import { test, expect } from '@playwright/test';

test.describe('locators', () => {
  test('getByRole, getByLabel, getByText exact, and filter({ visible, hasText })', async ({ page }) => {
    await page.goto('/form');

    await page.getByLabel('Username').fill('alice');
    await expect(page.getByLabel('Username')).toHaveValue('alice');
    await expect(page.getByRole('button', { name: 'Submit', exact: true })).toBeVisible();
    await expect(page.getByText('Alpha', { exact: true })).toHaveCount(1);

    const visibleItems = page.locator('#items li').filter({ visible: true });
    await expect(visibleItems).toHaveCount(2);
    await expect(visibleItems.filter({ hasText: 'Beta' })).toHaveCount(1);
    await expect(page.locator('#items li').filter({ visible: false })).toHaveCount(1);
  });

  test('Locator.describe attaches custom description reflected in timeout errors', async ({ page }) => {
    await page.goto('/form');

    const base = page.locator('#definitely-missing-control');
    const described = base.describe('Primary Submit Control');
    expect(described).not.toBe(base);

    const err = await described.click({ timeout: 250 }).catch((e: unknown) => e as Error);
    expect(err).toBeInstanceOf(Error);
    expect((err as Error).message).toContain('Primary Submit Control');
  });

  test('Locator.frameLocator chains from container locator into child iframe', async ({ page }) => {
    await page.goto('/frames');

    const childBtn = page
      .locator('#frame-host')
      .frameLocator('iframe[name="child-frame"]')
      .locator('#child-btn');

    await expect(childBtn).toHaveText('Child Action');
    await childBtn.click();
    await expect(childBtn).toHaveText('child-clicked');
  });

  test('locator.fill({ force: true }) fills obscured input while default fill fails', async ({ page }) => {
    await page.goto('/form');
    const covered = page.locator('#covered-input');

    const blockedErr = await covered.fill('blocked', { timeout: 300 }).catch((e: unknown) => e as Error);
    expect(blockedErr).toBeInstanceOf(Error);
    await expect(covered).toHaveValue('');

    await covered.fill('forced-value', { force: true });
    await expect(covered).toHaveValue('forced-value');
  });

  test('locator.selectOption({ force: true }) selects option on obscured select', async ({ page }) => {
    await page.goto('/form');
    const coveredSelect = page.locator('#covered-select');

    const blockedErr = await coveredSelect.selectOption('two', { timeout: 300 }).catch((e: unknown) => e as Error);
    expect(blockedErr).toBeInstanceOf(Error);
    await expect(coveredSelect).toHaveValue('one');

    const selected = await coveredSelect.selectOption('three', { force: true });
    expect(selected).toEqual(['three']);
    await expect(coveredSelect).toHaveValue('three');
  });

  test('locator.click({ delay }) holds pointer down for requested duration', async ({ page }) => {
    await page.goto('/form');
    await page.locator('#delay-btn').click({ delay: 120 });

    const elapsed = await page.evaluate(() => (window as unknown as { __clickDelayMs: number }).__clickDelayMs);
    expect(typeof elapsed).toBe('number');
    expect(elapsed).toBeGreaterThanOrEqual(90);
  });

  test('locator.dragTo({ trial: true }) runs actionability without moving element', async ({ page }) => {
    await page.goto('/form');
    await page.locator('#drag-source').dragTo(page.locator('#drag-target'), { trial: true });

    await expect(page.locator('#drag-status')).toHaveText('idle');
    const log = await page.evaluate(() => (window as unknown as { __dragLog: { moved: boolean; down: unknown } }).__dragLog);
    expect(log.moved).toBe(false);
    expect(log.down).toBeNull();
  });

  test('locator.dragTo({ sourcePosition, targetPosition }) drags with exact offsets', async ({ page }) => {
    await page.goto('/form');
    await page.locator('#drag-source').dragTo(page.locator('#drag-target'), {
      sourcePosition: { x: 24, y: 18 },
      targetPosition: { x: 42, y: 36 },
    });

    await expect(page.locator('#drag-status')).toHaveText('dropped');
    const log = await page.evaluate(
      () =>
        (window as unknown as {
          __dragLog: {
            moved: boolean;
            down: { x: number; y: number } | null;
            up: { x: number; y: number } | null;
          };
        }).__dragLog
    );
    expect(log.moved).toBe(true);
    expect(log.down).not.toBeNull();
    expect(log.up).not.toBeNull();
    expect(Math.abs(log.down!.x - 24)).toBeLessThanOrEqual(2);
    expect(Math.abs(log.down!.y - 18)).toBeLessThanOrEqual(2);
    expect(Math.abs(log.up!.x - 42)).toBeLessThanOrEqual(2);
    expect(Math.abs(log.up!.y - 36)).toBeLessThanOrEqual(2);
  });

  test('Page.setChecked checks and unchecks checkbox cleanly', async ({ page }) => {
    await page.goto('/form');
    await expect(page.locator('#agree')).not.toBeChecked();

    await page.setChecked('#agree', true);
    await expect(page.locator('#agree')).toBeChecked();

    await page.setChecked('#agree', false);
    await expect(page.locator('#agree')).not.toBeChecked();
  });

  test('Page.dispatchEvent dispatches custom DOM event with detail payload', async ({ page }) => {
    await page.goto('/form');
    await page.dispatchEvent('#event-target', 'conformance-ping', {
      detail: { source: 'page.dispatchEvent', count: 7 },
    });

    const received = await page.evaluate(() => (window as unknown as { __customDetail: unknown }).__customDetail);
    expect(received).toEqual({ source: 'page.dispatchEvent', count: 7 });
  });

  test('Page.type enters text sequentially into input', async ({ page }) => {
    await page.goto('/form');
    await page.type('#type-input', 'playright', { delay: 5 });
    await expect(page.locator('#type-input')).toHaveValue('playright');
  });

  test('Page.tap dispatches tap interaction in touch-enabled context', async ({ browser, baseURL }) => {
    const ctx = await browser.newContext({ hasTouch: true });
    try {
      const p = await ctx.newPage();
      await p.goto(`${baseURL}/form`);
      await p.tap('#tap-btn');
      const events = await p.evaluate(() => (window as unknown as { __tapEvents: string[] }).__tapEvents);
      expect(events).toContain('touchstart');
      expect(events).toContain('touchend');
      expect(events).toContain('click');
    } finally {
      await ctx.close();
    }
  });
});
