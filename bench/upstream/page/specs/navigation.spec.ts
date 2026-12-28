import { test, expect } from '@playwright/test';

test.describe('navigation', () => {
  test('goto loads document and returns 200 Response with url, headers, and text', async ({ page, baseURL }) => {
    const response = await page.goto('/page-a');
    expect(response).not.toBeNull();
    expect(response!.status()).toBe(200);
    expect(response!.ok()).toBe(true);
    expect(response!.url()).toBe(`${baseURL}/page-a`);
    const headers = await response!.allHeaders();
    expect(headers['content-type']).toContain('text/html');
    expect(await response!.text()).toContain('alpha-document');
    await expect(page).toHaveTitle('Page A');
    await expect(page.locator('#marker')).toHaveText('alpha-document');
  });

  test('goto follows 302 -> 302 -> 200 redirect chain and exposes redirectedFrom chain', async ({ page, baseURL }) => {
    const response = await page.goto('/redirect/1');
    expect(response).not.toBeNull();
    expect(response!.status()).toBe(200);
    expect(response!.url()).toBe(`${baseURL}/redirect/final`);
    await expect(page.locator('h1')).toHaveText('Redirect Final');

    const finalReq = response!.request();
    const hop2 = finalReq.redirectedFrom();
    expect(hop2).not.toBeNull();
    expect(hop2!.url()).toBe(`${baseURL}/redirect/2`);
    const hop1 = hop2!.redirectedFrom();
    expect(hop1).not.toBeNull();
    expect(hop1!.url()).toBe(`${baseURL}/redirect/1`);
    expect(hop1!.redirectedFrom()).toBeNull();
  });

  test('goto({ referer }) sends explicit Referer header echoed by server', async ({ page }) => {
    const customReferer = 'https://upstream.example.test/from-spec';
    const response = await page.goto('/referer', { referer: customReferer });
    expect(response).not.toBeNull();
    expect(response!.status()).toBe(200);
    expect(response!.headers()['x-echo-referer']).toBe(customReferer);
    await expect(page.locator('#referer')).toHaveText(customReferer);
  });

  test('goBack() at history start returns null', async ({ page }) => {
    await page.goto('/page-a');
    const back = await page.goBack();
    expect(back).toBeNull();
    await expect(page).toHaveURL(/\/page-a$/);
  });

  test('goForward() at history end returns null', async ({ page }) => {
    await page.goto('/page-a');
    const forward = await page.goForward();
    expect(forward).toBeNull();
    await expect(page).toHaveURL(/\/page-a$/);
  });

  test('goBack() and goForward() across HTTP pages return real Response objects', async ({ page, baseURL }) => {
    await page.goto('/page-a');
    await page.goto('/page-b');
    await expect(page.locator('#marker')).toHaveText('beta-document');

    const backRes = await page.goBack();
    expect(backRes).not.toBeNull();
    expect(backRes!.status()).toBe(200);
    expect(backRes!.ok()).toBe(true);
    expect(backRes!.url()).toBe(`${baseURL}/page-a`);
    expect((await backRes!.allHeaders())['content-type']).toContain('text/html');
    expect(await backRes!.text()).toContain('alpha-document');
    await expect(page.locator('#marker')).toHaveText('alpha-document');

    const fwdRes = await page.goForward();
    expect(fwdRes).not.toBeNull();
    expect(fwdRes!.status()).toBe(200);
    expect(fwdRes!.ok()).toBe(true);
    expect(fwdRes!.url()).toBe(`${baseURL}/page-b`);
    expect(await fwdRes!.text()).toContain('beta-document');
    await expect(page.locator('#marker')).toHaveText('beta-document');
  });

  test('goBack() across same-document hash and pushState returns null while updating URL', async ({ page }) => {
    await page.goto('/hash-page');
    await page.locator('#hash-one').click();
    await expect(page).toHaveURL(/\/hash-page#section-1$/);

    const backFromHash = await page.goBack();
    expect(backFromHash).toBeNull();
    await expect(page).toHaveURL(/\/hash-page$/);

    await page.locator('#push-btn').click();
    await expect(page).toHaveURL(/\/hash-page\/pushed$/);

    const backFromPush = await page.goBack();
    expect(backFromPush).toBeNull();
    await expect(page).toHaveURL(/\/hash-page$/);
  });

  test('reload() re-fetches document and returns 200 Response', async ({ page, baseURL }) => {
    await page.goto('/page-a');
    await page.evaluate(() => {
      document.getElementById('marker')!.textContent = 'mutated';
    });
    await expect(page.locator('#marker')).toHaveText('mutated');

    const response = await page.reload();
    expect(response).not.toBeNull();
    expect(response!.status()).toBe(200);
    expect(response!.url()).toBe(`${baseURL}/page-a`);
    await expect(page.locator('#marker')).toHaveText('alpha-document');
  });

  test('waitForURL matches glob and RegExp after client-side navigation', async ({ page }) => {
    await page.goto('/');
    await Promise.all([
      page.waitForURL('**/page-a'),
      page.locator('#link-a').click(),
    ]);
    await expect(page.locator('#marker')).toHaveText('alpha-document');

    await Promise.all([
      page.waitForURL(/\/page-b$/),
      page.locator('#to-b').click(),
    ]);
    await expect(page.locator('#marker')).toHaveText('beta-document');
  });
});
