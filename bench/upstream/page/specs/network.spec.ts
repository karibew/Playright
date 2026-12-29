import { test, expect } from '@playwright/test';

test.describe('network', () => {
  test('route.fulfill intercepts API request with custom status, headers, and JSON body', async ({ page }) => {
    await page.route('**/api/json*', async (route) => {
      await route.fulfill({
        status: 201,
        headers: { 'x-mocked': 'conformance' },
        json: { ok: false, mocked: true },
      });
    });

    await page.goto('/');
    const result = await page.evaluate(async () => {
      const resp = await fetch('/api/json?source=spec');
      return {
        status: resp.status,
        header: resp.headers.get('x-mocked'),
        body: await resp.json(),
      };
    });

    expect(result).toEqual({
      status: 201,
      header: 'conformance',
      body: { ok: false, mocked: true },
    });
  });

  test('route.continue({ headers }) preserves wire Cookie and deletes omitted headers', async ({ context, page, baseURL }) => {
    await context.addCookies([
      { name: 'session_id', value: 'cookie-keep-180', url: baseURL! },
    ]);

    await page.route('**/api/echo*', async (route) => {
      const headers = { ...route.request().headers() };
      delete headers['x-remove-me'];
      headers['x-added'] = 'v180';
      await route.continue({ headers });
    });

    await page.goto('/');
    const [req, echo] = await Promise.all([
      page.waitForRequest('**/api/echo*'),
      page.evaluate(async () => {
        const resp = await fetch('/api/echo?case=route-headers', {
          headers: {
            'x-keep-me': 'stay',
            'x-remove-me': 'must-be-deleted',
          },
        });
        return resp.json();
      }),
    ]);

    expect(echo.headers['cookie']).toContain('session_id=cookie-keep-180');
    expect(echo.headers['x-keep-me']).toBe('stay');
    expect(echo.headers['x-added']).toBe('v180');
    expect(echo.headers['x-remove-me']).toBeUndefined();

    const wireHeaders = await req.allHeaders();
    expect(wireHeaders['cookie']).toContain('session_id=cookie-keep-180');
    expect(wireHeaders['x-added']).toBe('v180');
    expect(wireHeaders['x-remove-me']).toBeUndefined();
  });

  test('route.abort rejects in-flight fetch and emits requestfailed', async ({ page }) => {
    await page.route('**/api/json*', (route) => route.abort('failed'));
    await page.goto('/');

    const [failedReq, fetchErr] = await Promise.all([
      page.waitForEvent('requestfailed', (r) => r.url().includes('/api/json')),
      page.evaluate(async () => {
        try {
          await fetch('/api/json?abort=1');
          return null;
        } catch (err) {
          return String(err);
        }
      }),
    ]);

    expect(failedReq.url()).toContain('/api/json?abort=1');
    expect(failedReq.failure()).not.toBeNull();
    expect(fetchErr).not.toBeNull();
  });

  test('route({ times: 1 }) intercepts once then falls through to server', async ({ page }) => {
    await page.route(
      '**/api/json*',
      (route) => route.fulfill({ json: { ok: false, first: true } }),
      { times: 1 }
    );
    await page.goto('/');

    const results = await page.evaluate(async () => [
      await (await fetch('/api/json?n=1')).json(),
      await (await fetch('/api/json?n=2')).json(),
    ]);

    expect(results[0]).toEqual({ ok: false, first: true });
    expect(results[1]).toEqual({ ok: true, method: 'GET', query: { n: '2' } });
  });

  test('Page.setExtraHTTPHeaders sends custom headers on navigation and subresources', async ({ page }) => {
    await page.setExtraHTTPHeaders({ 'x-page-extra': 'from-page' });
    await page.goto('/');

    const echo = await page.evaluate(async () => {
      const resp = await fetch('/api/echo?case=extra');
      return resp.json();
    });

    expect(echo.headers['x-page-extra']).toBe('from-page');
  });

  test('BrowserContext cookies addCookies, cookies(url), and clearCookies filters', async ({ context, page, baseURL }) => {
    await context.addCookies([
      { name: 'alpha', value: '1', url: baseURL! },
      { name: 'beta', value: '2', url: baseURL! },
      { name: 'other_domain', value: '3', domain: 'other.example.test', path: '/' },
    ]);

    const scoped = await context.cookies(baseURL!);
    expect(scoped.map((c) => c.name).sort()).toEqual(['alpha', 'beta']);

    await page.goto('/');
    const seenByServer = await page.evaluate(async () => (await fetch('/cookies')).json());
    expect(seenByServer.cookies).toEqual({ alpha: '1', beta: '2' });

    await context.clearCookies({ name: 'alpha' });
    const remaining = await context.cookies(baseURL!);
    expect(remaining.map((c) => c.name)).toEqual(['beta']);
  });

  test('conditional 304 revalidation returns 304 on matching ETag', async ({ page }) => {
    await page.goto('/');

    const [firstResp, firstBody] = await Promise.all([
      page.waitForResponse('**/revalidate'),
      page.evaluate(async () => (await fetch('/revalidate')).json()),
    ]);
    expect(firstResp.status()).toBe(200);
    const etag = firstResp.headers()['etag'];
    expect(etag).toBe('"v1-conformance"');
    expect(firstBody).toEqual({ version: 1, payload: 'fresh-payload' });

    const [secondResp, secondStatus] = await Promise.all([
      page.waitForResponse('**/revalidate'),
      page.evaluate(async (tag) => {
        const resp = await fetch('/revalidate', {
          headers: { 'if-none-match': tag },
        });
        return resp.status;
      }, etag),
    ]);
    expect(secondResp.status()).toBe(304);
    expect(secondStatus).toBe(304);
  });

  test('BrowserContext.setHTTPCredentials authenticates 401 endpoint and null revokes access', async ({ context, page }) => {
    const deniedBefore = await page.goto('/auth/page');
    expect(deniedBefore).not.toBeNull();
    expect(deniedBefore!.status()).toBe(401);

    await context.setHTTPCredentials({ username: 'user', password: 'pass' });
    const granted = await page.goto('/auth/page?step=granted');
    expect(granted).not.toBeNull();
    expect(granted!.status()).toBe(200);
    await expect(page.locator('h1')).toHaveText('Protected Area');

    await context.setHTTPCredentials(null);
    const deniedAfter = await page.goto('/auth/page?step=revoked');
    expect(deniedAfter).not.toBeNull();
    expect(deniedAfter!.status()).toBe(401);
  });

  test('BrowserContext.prependListener invokes prepended listener before existing listeners', async ({ context }) => {
    const order: string[] = [];
    const onFirst = () => order.push('existing');
    const onPrepended = () => order.push('prepended');

    context.on('page', onFirst);
    context.prependListener('page', onPrepended);

    const extraPage = await context.newPage();
    try {
      expect(order).toEqual(['prepended', 'existing']);
    } finally {
      context.off('page', onFirst);
      context.off('page', onPrepended);
      await extraPage.close();
    }
  });

  test('request and response events preserve Request object identity and finished() resolves null', async ({ page }) => {
    const seen = new Set<unknown>();
    let matchedResponse = 0;
    let matchedFinished = 0;

    page.on('request', (req) => {
      if (req.url().includes('/api/json')) seen.add(req);
    });
    page.on('response', (res) => {
      if (res.url().includes('/api/json') && seen.has(res.request())) matchedResponse++;
    });
    page.on('requestfinished', (req) => {
      if (req.url().includes('/api/json') && seen.has(req)) matchedFinished++;
    });

    await page.goto('/');
    const [resp] = await Promise.all([
      page.waitForResponse('**/api/json*'),
      page.evaluate(() => fetch('/api/json?id=check').then((r) => r.json())),
    ]);

    expect(await resp.finished()).toBeNull();
    await expect.poll(() => ({ matchedResponse, matchedFinished })).toEqual({
      matchedResponse: 1,
      matchedFinished: 1,
    });
  });

  test('slow endpoint resolves cleanly via waitForResponse', async ({ page }) => {
    await page.goto('/');
    const [resp, payload] = await Promise.all([
      page.waitForResponse('**/slow*'),
      page.evaluate(async () => (await fetch('/slow?ms=150')).json()),
    ]);
    expect(resp.status()).toBe(200);
    expect(payload).toEqual({ delayedMs: 150 });
  });
});
