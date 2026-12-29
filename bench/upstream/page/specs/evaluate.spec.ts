import { test, expect } from '@playwright/test';

test.describe('evaluate', () => {
  test('evaluate round-trips primitives, nested objects, arrays, and key order', async ({ page }) => {
    await page.goto('/');
    const result = await page.evaluate((input) => ({
      z: input.count + 1,
      a: [true, null, input.label],
      nested: { second: 2, first: 1 },
    }), { count: 41, label: 'ok' });

    expect(result).toEqual({
      z: 42,
      a: [true, null, 'ok'],
      nested: { second: 2, first: 1 },
    });
    expect(Object.keys(result)).toEqual(['z', 'a', 'nested']);
    expect(Object.keys(result.nested)).toEqual(['second', 'first']);
  });

  test('evaluate round-trips special JS values (Date, RegExp, Map, Set, NaN, -0, Infinity, BigInt)', async ({ page }) => {
    await page.goto('/');
    const result = await page.evaluate(() => ({
      date: new Date('2025-01-02T03:04:05.000Z'),
      regex: /hello-\d+/gi,
      map: new Map([['k', 99]]),
      set: new Set(['x', 'y']),
      nan: NaN,
      negZero: -0,
      inf: Infinity,
      big: 9007199254740993n,
      undef: undefined,
    }));

    expect(result.date).toBeInstanceOf(Date);
    expect(result.date.toISOString()).toBe('2025-01-02T03:04:05.000Z');
    expect(result.regex).toBeInstanceOf(RegExp);
    expect(result.regex.source).toBe('hello-\\d+');
    expect(result.regex.flags).toBe('gi');
    expect(result.map).toBeInstanceOf(Map);
    expect(result.map.get('k')).toBe(99);
    expect(result.set).toBeInstanceOf(Set);
    expect([...result.set]).toEqual(['x', 'y']);
    expect(Number.isNaN(result.nan)).toBe(true);
    expect(Object.is(result.negZero, -0)).toBe(true);
    expect(result.inf).toBe(Infinity);
    expect(result.big).toBe(9007199254740993n);
    expect(result.undef).toBeUndefined();
  });

  test('evaluate awaits returned Promise and propagates page-side Error message', async ({ page }) => {
    await page.goto('/');
    const resolved = await page.evaluate(
      () => new Promise<string>((resolve) => setTimeout(() => resolve('async-done'), 30))
    );
    expect(resolved).toBe('async-done');

    const err = await page
      .evaluate(() => {
        throw new Error('boom-from-page');
      })
      .catch((e: unknown) => e as Error);
    expect(err).toBeInstanceOf(Error);
    expect((err as Error).message).toContain('boom-from-page');
  });

  test('evaluateHandle passes JSHandle back into evaluate and disposes cleanly', async ({ page }) => {
    await page.goto('/');
    const handle = await page.evaluateHandle(() => ({ multiplier: 6, base: 7 }));
    try {
      const product = await page.evaluate((obj) => obj.multiplier * obj.base, handle);
      expect(product).toBe(42);
    } finally {
      await handle.dispose();
    }
  });

  test('exposeFunction invokes Node callback from page JS and returns value', async ({ page }) => {
    await page.exposeFunction('computeChecksum', (text: string, salt: number) => `${text}:${salt * 2}`);
    await page.goto('/');

    const result = await page.evaluate(() =>
      (window as unknown as { computeChecksum: (t: string, s: number) => Promise<string> }).computeChecksum('abc', 21)
    );
    expect(result).toBe('abc:42');
  });

  test('addInitScript runs before page scripts on initial navigation and reload', async ({ page }) => {
    await page.addInitScript(() => {
      (window as unknown as { __initMarker: string }).__initMarker = 'injected-before-load';
    });

    await page.goto('/page-a');
    expect(await page.evaluate(() => (window as unknown as { __initMarker: string }).__initMarker)).toBe(
      'injected-before-load'
    );

    await page.reload();
    expect(await page.evaluate(() => (window as unknown as { __initMarker: string }).__initMarker)).toBe(
      'injected-before-load'
    );
  });

  test('waitForFunction resolves when page predicate becomes truthy', async ({ page }) => {
    await page.goto('/');
    await page.evaluate(() => {
      (window as unknown as { __readyStep: number }).__readyStep = 0;
      setTimeout(() => {
        (window as unknown as { __readyStep: number }).__readyStep = 3;
      }, 100);
    });

    const handle = await page.waitForFunction(
      (target) => {
        const current = (window as unknown as { __readyStep: number }).__readyStep;
        return current >= target ? current : false;
      },
      3,
      { timeout: 2_000 }
    );
    expect(await handle.jsonValue()).toBe(3);
  });
});
