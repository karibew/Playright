import { test, expect } from './fixtures/test';

// Sprint 42 ends on 2026-03-20 (see server/seed.json).
test.describe('Today widget and sprint countdown', () => {
  const cases = [
    { now: '2026-03-15T08:30:00Z', greeting: 'Good morning', date: 'Sunday, March 15, 2026', countdown: 'Sprint 42 ends in 5 days' },
    { now: '2026-03-19T13:00:00Z', greeting: 'Good afternoon', date: 'Thursday, March 19, 2026', countdown: 'Sprint 42 ends tomorrow' },
    { now: '2026-03-20T21:45:00Z', greeting: 'Good evening', date: 'Friday, March 20, 2026', countdown: 'Sprint 42 ends today' },
    { now: '2026-03-23T09:00:00Z', greeting: 'Good morning', date: 'Monday, March 23, 2026', countdown: 'Sprint 42 ended 3 days ago' },
  ];

  for (const { now, greeting, date, countdown } of cases) {
    test(`at ${now}`, async ({ page }) => {
      await page.clock.setFixedTime(new Date(now));
      await page.goto('/dashboard');

      const widget = page.getByTestId('today-widget');
      await expect(widget).toContainText(`${greeting}. Today is ${date}.`);
      await expect(page.getByTestId('sprint-countdown')).toHaveText(countdown);
    });
  }

  test.describe('in Tokyo', () => {
    test.use({ timezoneId: 'Asia/Tokyo' });

    test('uses the local date rather than the UTC date', async ({ page }) => {
      // 23:30 UTC on the 19th is already 08:30 on the 20th in Tokyo.
      await page.clock.install({ time: new Date('2026-03-19T23:30:00Z') });
      await page.goto('/dashboard');

      await expect(page.getByTestId('today-widget').locator('time')).toHaveAttribute('datetime', '2026-03-20');
      await expect(page.getByTestId('sprint-countdown')).toHaveText('Sprint 42 ends today');
      await expect(page.locator('#greeting')).toHaveText('Good morning');
    });
  });
});
