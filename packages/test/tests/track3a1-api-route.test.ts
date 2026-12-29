import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import { describe, it } from 'node:test';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { BrowserContextImpl } from '../src/browserContext.ts';
import { expect } from '../src/expect.ts';
import { FrameLocatorImpl, LocatorImpl } from '../src/locator.ts';
import { dispatchRouteIntercept, makeRequest } from '../src/networkTypes.ts';
import type { ManagedRequest } from '../src/networkTypes.ts';
import { PageImpl } from '../src/page.ts';
import { PlayRightRpcError } from '../src/ipc.ts';
import type { DaemonSocketClient } from '../src/ipc.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));

type SentCall = {
  sessionId: string;
  cmd: string;
  args: Record<string, unknown>;
};

function createFakeClient(
  handler?: (call: SentCall) => unknown | Promise<unknown>
): { client: DaemonSocketClient; calls: SentCall[] } {
  const calls: SentCall[] = [];
  const client = {
    async send(sessionId: string, cmd: string, args: Record<string, unknown> = {}) {
      const entry: SentCall = { sessionId, cmd, args };
      calls.push(entry);
      const payload = handler ? await handler(entry) : {};
      return { ok: true, data: { payload } };
    },
    close() {},
    setSessionSlowMo() {},
    setSessionHook() {},
  } as unknown as DaemonSocketClient;
  return { client, calls };
}

describe('T3A-1 Locator.describe(), _describe(), and frameLocator()', () => {
  it('Locator.describe(description) clones locator, surfaces description in errors/toString, and keeps _describe() internal', async () => {
    const { client } = createFakeClient(({ cmd, args }) => {
      if (cmd === 'assert_locator') {
        throw new PlayRightRpcError({
          code: 'ASSERTION_FAILED',
          message: 'not visible',
          retryable: false,
        });
      }
      if (cmd === 'locator_action') {
        const action = (args.action as { action?: string } | undefined)?.action;
        if (action === 'click') {
          throw new PlayRightRpcError({
            code: 'ELEMENT_NOT_FOUND',
            message: 'Element not found',
            retryable: true,
          });
        }
        if (action === 'hover') {
          throw new PlayRightRpcError({
            code: 'STRICT_MODE_VIOLATION',
            message: 'Strict mode violation: resolved to 2 elements',
            retryable: false,
          });
        }
      }
      if (cmd === 'locator_query') {
        const q = (args.query as { query?: string } | undefined)?.query;
        if (q === 'text_content') {
          throw new PlayRightRpcError({
            code: 'TIMEOUT',
            message: 'Timed out waiting for element',
            retryable: false,
          });
        }
        return { __pr_eval_error: 'boom' };
      }
      return {};
    });

    const base = new LocatorImpl(client, 'sess-loc', [{ kind: 'css', selector: 'button.submit' }]);
    assert.equal(base._describe(), 'locator("button.submit")');

    const described = base.describe('Submit order button') as LocatorImpl;
    assert.notEqual(described, base, 'describe() must return a new cloned Locator');
    assert.deepEqual(described.chain, base.chain, 'describe() must preserve locator chain steps');
    assert.equal(base._describe(), 'locator("button.submit")', 'base locator must not be mutated');
    assert.equal(described._describe(), 'Submit order button');
    assert.match(described.toString(), /Submit order button/);

    // Re-describing clones again without mutating the first described locator.
    const redescribed = described.describe('Primary CTA') as LocatorImpl;
    assert.equal(described._describe(), 'Submit order button');
    assert.equal(redescribed._describe(), 'Primary CTA');

    // Child locator derived from a described locator does NOT inherit parent description.
    const child = described.locator('span.label') as LocatorImpl;
    assert.equal(child._describe(), 'locator("button.submit").locator("span.label")');

    // Error messages surface custom description across actions, queries, waitFor, evaluate, and expect assertions.
    await assert.rejects(
      () => described.click({ timeout: 250 }),
      /Submit order button/
    );
    await assert.rejects(
      () => described.hover({ timeout: 250 }),
      /Submit order button/
    );
    await assert.rejects(
      () => described.textContent({ timeout: 250 }),
      /Submit order button/
    );
    await assert.rejects(
      () => described.waitFor({ state: 'visible', timeout: 50 }),
      /Submit order button/
    );
    await assert.rejects(
      () => described.evaluate('(el) => el.textContent'),
      /Submit order button/
    );
    await assert.rejects(
      () => expect(described).toBeVisible({ timeout: 50 }),
      /Submit order button/
    );
  });

  it('Locator.frameLocator(selector) scopes iframe owner under parent locator chain', () => {
    const { client } = createFakeClient();
    const section = new LocatorImpl(client, 'sess-fl', [{ kind: 'css', selector: 'section.checkout' }]);
    const frameLoc = section.frameLocator('iframe#payment');
    assert.ok(frameLoc instanceof FrameLocatorImpl);

    const owner = frameLoc.owner() as LocatorImpl;
    assert.deepEqual(owner.chain.steps, [
      { kind: 'css', selector: 'section.checkout' },
      { kind: 'css', selector: 'iframe#payment' },
    ]);

    const innerBtn = frameLoc.locator('button.pay') as LocatorImpl;
    assert.deepEqual(innerBtn.chain.steps, [
      { kind: 'css', selector: 'section.checkout' },
      { kind: 'css', selector: 'iframe#payment' },
      { kind: 'enter_frame' },
      { kind: 'css', selector: 'button.pay' },
    ]);
  });
});

describe('T3A-1 Page, BrowserContext, and Browser public API surface', () => {
  it('Page implements setExtraHTTPHeaders, dispatchEvent, setChecked, tap, and type with optionGuard', async () => {
    const { client, calls } = createFakeClient(({ cmd }) => {
      if (cmd === 'locator_query') return { __pr_val: null };
      return {};
    });
    const page = new PageImpl(client, '/tmp/unused.sock', 'sess-page', { isPrimary: true });

    // setExtraHTTPHeaders (page-scoped RPC + CRLF/NUL injection validation)
    await page.setExtraHTTPHeaders({ 'X-Trace': 'abc', 'X-Num': '42' });
    assert.equal(calls.at(-1)?.cmd, 'page_set_extra_headers');
    assert.deepEqual(calls.at(-1)?.args, { headers: { 'X-Trace': 'abc', 'X-Num': '42' } });
    await assert.rejects(
      () => page.setExtraHTTPHeaders(null as unknown as Record<string, string>),
      TypeError
    );
    const callsBeforeInvalidPageHeaders = calls.length;
    for (const bad of [
      { 'X-Bad\r\nInjected': '1' },
      { 'X-Bad\nName': '1' },
      { 'X-Bad\0Name': '1' },
      { '': 'empty-name' },
      { 'X-Ok': 'val\r\nX-Injected: evil' },
      { 'X-Ok': 'val\nline2' },
      { 'X-Ok': 'val\0nul' },
    ]) {
      await assert.rejects(
        () => page.setExtraHTTPHeaders(bad),
        /invalid header (name|value)/
      );
    }
    assert.equal(calls.length, callsBeforeInvalidPageHeaders, 'invalid page headers must fail before RPC');

    // context.setExtraHTTPHeaders also validates CR/LF/NUL before sending context_set_extra_headers
    const ctxForHeaders = new BrowserContextImpl(page);
    await ctxForHeaders.setExtraHTTPHeaders({ 'X-Ctx': 'tenant-1' });
    assert.equal(calls.at(-1)?.cmd, 'context_set_extra_headers');
    assert.deepEqual(calls.at(-1)?.args, { headers: { 'X-Ctx': 'tenant-1' } });
    const callsBeforeInvalidCtxHeaders = calls.length;
    await assert.rejects(
      () => ctxForHeaders.setExtraHTTPHeaders(null as unknown as Record<string, string>),
      TypeError
    );
    for (const bad of [
      { 'X-Bad\r\n': '1' },
      { 'X-Bad\0': '1' },
      { 'X-Ok': 'bad\r\nvalue' },
      { 'X-Ok': 'bad\0value' },
    ]) {
      await assert.rejects(
        () => ctxForHeaders.setExtraHTTPHeaders(bad),
        /invalid header (name|value)/
      );
    }
    assert.equal(calls.length, callsBeforeInvalidCtxHeaders, 'invalid context headers must fail before RPC');

    // dispatchEvent (non-strict defaults to .first(); strict: true omits .first() and strips strict before optionGuard)
    await page.dispatchEvent('#btn', 'click', { detail: 7 }, { strict: true, timeout: 1234 });
    const dispatchStrict = calls.at(-1)!;
    assert.equal(dispatchStrict.cmd, 'locator_query');
    assert.deepEqual(dispatchStrict.args.locator, { steps: [{ kind: 'css', selector: '#btn' }] });
    assert.equal(dispatchStrict.args.timeout_ms, 1234);

    await page.dispatchEvent('#btn', 'click');
    const dispatchDefault = calls.at(-1)!;
    assert.deepEqual(dispatchDefault.args.locator, {
      steps: [
        { kind: 'css', selector: '#btn' },
        { kind: 'nth', index: 0 },
      ],
    });

    await assert.rejects(
      () =>
        page.dispatchEvent('#btn', 'click', undefined, {
          bogusOption: true,
        } as Record<string, unknown>),
      /unsupported option "bogusOption"/
    );

    // setChecked(true / false)
    await page.setChecked('#agree', true, { force: true, strict: true });
    assert.equal(calls.at(-1)?.cmd, 'locator_action');
    assert.deepEqual(calls.at(-1)?.args.locator, { steps: [{ kind: 'css', selector: '#agree' }] });
    assert.equal((calls.at(-1)?.args.action as Record<string, unknown>).action, 'check');
    assert.equal((calls.at(-1)?.args.action as Record<string, unknown>).force, true);

    await page.setChecked('#agree', false);
    assert.equal((calls.at(-1)?.args.action as Record<string, unknown>).action, 'uncheck');
    await assert.rejects(
      () => page.setChecked('#agree', true, { badOpt: 1 } as Record<string, unknown>),
      /unsupported option "badOpt"/
    );

    // tap
    await page.tap('#touch-me', { position: { x: 4, y: 8 }, strict: true });
    assert.equal(calls.at(-1)?.cmd, 'locator_action');
    assert.equal((calls.at(-1)?.args.action as Record<string, unknown>).action, 'tap');
    assert.deepEqual((calls.at(-1)?.args.action as Record<string, unknown>).position, { x: 4, y: 8 });
    await assert.rejects(
      () => page.tap('#touch-me', { bogusTap: 1 } as Record<string, unknown>),
      /unsupported option "bogusTap"/
    );

    // type
    await page.type('#name', 'Ada', { delay: 15, noWaitAfter: true, strict: true });
    assert.equal(calls.at(-1)?.cmd, 'locator_action');
    assert.deepEqual(calls.at(-1)?.args.action, {
      action: 'press_sequentially',
      text: 'Ada',
      delay_ms: 15,
    });
    assert.equal(calls.at(-1)?.args.settle_mode, 'none');
    await assert.rejects(
      () => page.type('#name', 'Ada', { bogusType: 1 } as Record<string, unknown>),
      /unsupported option "bogusType"/
    );
  });

  it('BrowserContext.prependListener runs listener before existing on() listeners and returns this', async () => {
    const { client } = createFakeClient();
    const page = new PageImpl(client, '/tmp/unused.sock', 'sess-ctx', { isPrimary: true });
    const ctx = new BrowserContextImpl(page);
    const order: string[] = [];

    const first = () => {
      order.push('on-first');
    };
    const prepended = () => {
      order.push('prepend-second');
    };

    assert.equal(ctx.on('close', first), ctx);
    assert.equal(ctx.prependListener('close', prepended), ctx);
    assert.equal(ctx.listenerCount('close'), 2);

    await ctx.close();
    assert.deepEqual(order, ['prepend-second', 'on-first']);
  });

  it('Browser.prependListener runs listener before existing on() listeners on disconnected', async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-t3a1-browser-'));
    const sockPath = path.join(tmpDir, 'mock.sock');
    const specPath = path.join(tmpDir, 'browser-prepend.spec.mjs');
    const distIndexJs = path.resolve(__dirname, '../dist/index.js');
    const distWorkerJs = path.resolve(__dirname, '../dist/worker.js');

    let nextSess = 1;
    const server = net.createServer((socket) => {
      let buf = Buffer.alloc(0);
      let handshook = false;
      socket.on('data', (chunk) => {
        buf = Buffer.concat([buf, chunk]);
        if (!handshook && buf.length >= 1) {
          if (buf[0] === 0x4a) buf = buf.subarray(1);
          handshook = true;
        }
        while (buf.length >= 4) {
          const len = buf.readUInt32LE(0);
          if (buf.length < 4 + len) break;
          const req = JSON.parse(buf.subarray(4, 4 + len).toString('utf8'));
          buf = buf.subarray(4 + len);
          let payload: Record<string, unknown> = {};
          if (req.command?.type === 'lease_test_context') {
            payload = {
              session_id: `mock-sess-${nextSess++}`,
              url: 'about:blank',
              viewport: { width: 1280, height: 720 },
            };
          } else if (req.command?.type === 'warm_engine') {
            payload = { ready: true, browser_version: '136.0.0.0' };
          }
          const body = Buffer.from(
            JSON.stringify({
              protocol_version: 1,
              request_id: req.request_id,
              session_id: req.session_id ?? 'mock-sess',
              status: 'ok',
              elapsed_ms: 0,
              data: { kind: 'ack', payload },
            }),
            'utf8'
          );
          const hdr = Buffer.alloc(4);
          hdr.writeUInt32LE(body.length, 0);
          socket.write(Buffer.concat([hdr, body]));
        }
      });
    });

    try {
      await new Promise<void>((resolve) => server.listen(sockPath, resolve));
      fs.writeFileSync(
        specPath,
        `
        import assert from 'node:assert/strict';
        import { test } from ${JSON.stringify(distIndexJs)};

        test('browser.prependListener fires before on()', async ({ browser }) => {
          const order = [];
          assert.equal(browser.on('disconnected', () => order.push('first')), browser);
          assert.equal(browser.prependListener('disconnected', () => order.push('prepended')), browser);
          assert.equal(browser.listenerCount('disconnected'), 2);
          await browser.close();
          assert.deepEqual(order, ['prepended', 'first']);
        });
        `,
        'utf8'
      );

      const job = {
        workerIndex: 0,
        socketPath: sockPath,
        engine: 'chromium',
        specFiles: [specPath],
        configDir: tmpDir,
        resultsDir: path.join(tmpDir, 'out'),
        updateSnapshots: false,
        retries: 0,
      };
      const result = await new Promise<{ status: number | null; stdout: string; stderr: string }>(
        (resolve, reject) => {
          const child = spawn(process.execPath, [distWorkerJs], {
            env: { ...process.env, PLAYRIGHT_WORKER_JOB: JSON.stringify(job) },
            stdio: ['ignore', 'pipe', 'pipe'],
          });
          let stdout = '';
          let stderr = '';
          child.stdout.on('data', (d) => (stdout += d.toString()));
          child.stderr.on('data', (d) => (stderr += d.toString()));
          child.on('error', reject);
          child.on('close', (status) => resolve({ status, stdout, stderr }));
        }
      );
      assert.equal(
        result.status,
        0,
        `worker exited ${result.status}\nstdout:\n${result.stdout}\nstderr:\n${result.stderr}`
      );
      assert.match(result.stdout, /"status":"passed"/);
    } finally {
      await new Promise<void>((resolve) => server.close(() => resolve()));
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });
});

describe('T3A-1 page.goBack() and page.goForward() returning Response | null', () => {
  it('returns real Response on HTTP history load and null on boundary / same-document / BFCache', async () => {
    let nextNavPayload: Record<string, unknown> = {};
    const { client, calls } = createFakeClient(({ cmd, args }) => {
      if (cmd === 'get_network') {
        if (args.since_seq !== undefined) {
          return [
            {
              seq: 11,
              kind: {
                type: 'http_request',
                resource_type: 'Document',
                url: nextNavPayload.url,
                method: 'GET',
                status: nextNavPayload.http_status ?? 200,
                request_headers: { accept: 'text/html', cookie: 'sid=hist1' },
                response_headers: { 'content-type': 'text/html', 'x-page': 'history' },
              },
            },
          ];
        }
        return [{ seq: 10, kind: { type: 'http_request', url: 'http://127.0.0.1:9999/init' } }];
      }
      if (cmd === 'navigate_history') {
        return nextNavPayload;
      }
      if (cmd === 'locator_query') {
        const q = (args.query as { query?: string } | undefined)?.query;
        if (q === 'page_content') return '<html><body>Page One</body></html>';
      }
      if (cmd === 'list_frames') return [];
      return {};
    });

    const page = new PageImpl(client, '/tmp/unused.sock', 'sess-hist', { isPrimary: true });

    // 1. Real HTTP goBack() -> Response with status, url, ok, headers, request headers, text
    nextNavPayload = { url: 'http://127.0.0.1:9999/page1', http_status: 200 };
    const backResp = await page.goBack();
    assert.ok(backResp, 'HTTP goBack() must return a Response');
    assert.equal(backResp.status(), 200);
    assert.equal(backResp.ok(), true);
    assert.equal(backResp.url(), 'http://127.0.0.1:9999/page1');
    assert.equal(await backResp.text(), '<html><body>Page One</body></html>');
    assert.equal((await backResp.allHeaders())['x-page'], 'history');
    assert.equal((await backResp.request().allHeaders()).cookie, 'sid=hist1');

    // Verify watermark (get_network) was sampled BEFORE navigate_history (matching reload())
    const navIdx = calls.findIndex((c) => c.cmd === 'navigate_history');
    const preWatermarkIdx = calls.findIndex((c) => c.cmd === 'get_network');
    assert.ok(preWatermarkIdx >= 0 && preWatermarkIdx < navIdx, 'goBack must record navSinceSeq before navigate_history');

    // 2. Boundary / same-document #hash / pushState / BFCache goBack() -> null
    nextNavPayload = { url: 'http://127.0.0.1:9999/page1#sec' };
    const hashBack = await page.goBack();
    assert.equal(hashBack, null, 'same-document / boundary goBack() without http_status must return null');
    assert.equal(page.url(), 'http://127.0.0.1:9999/page1#sec');

    // 3. Real HTTP goForward() with non-2xx status -> Response with status 404, ok === false
    nextNavPayload = { url: 'http://127.0.0.1:9999/missing', http_status: 404 };
    const fwdResp = await page.goForward();
    assert.ok(fwdResp, 'HTTP goForward() must return a Response');
    assert.equal(fwdResp.status(), 404);
    assert.equal(fwdResp.ok(), false);
    assert.equal(fwdResp.url(), 'http://127.0.0.1:9999/missing');

    // 4. Boundary goForward() -> null
    nextNavPayload = { url: 'http://127.0.0.1:9999/missing' };
    const boundaryFwd = await page.goForward();
    assert.equal(boundaryFwd, null, 'boundary goForward() must return null');
  });
});

describe('T3A-1 route.continue({ headers }) cookie preservation & header deletion', () => {
  it('lowercases overrideHeaders, preserves wire cookie, and does NOT resurrect deleted headers', async () => {
    let cachedReq: ManagedRequest | undefined;
    let routeDone!: () => void;
    const finished = new Promise<void>((r) => {
      routeDone = r;
    });

    dispatchRouteIntercept(
      {
        routeClient: {
          send: async () => ({ ok: true, data: {} }),
        } as unknown as DaemonSocketClient,
        socketPath: '/tmp/unused.sock',
        sessionId: 'sess-rt',
        browserContext: { engineName: 'chromium' } as unknown as BrowserContextImpl,
        handlerChain: () => [
          {
            matcher: () => true,
            cdpPattern: '*',
            handler: async (route) => {
              const nextHeaders = { ...route.request().headers() };
              delete nextHeaders['x-removed'];
              nextHeaders['X-Added'] = 'added-val';
              await route.continue({ headers: nextHeaders });
              routeDone();
            },
          },
        ],
        resolveRequest: (_p, fallback) => {
          cachedReq = fallback();
          return cachedReq;
        },
      },
      {
        intercept_id: 'ic-hdr',
        url: 'http://127.0.0.1:9999/echo',
        method: 'GET',
        resource_type: 'Fetch',
        headers: {
          accept: '*/*',
          'x-keep': 'yes',
          'x-removed': 'must-stay-gone',
        },
        request_id: 'req-hdr',
      }
    );

    await finished;
    await new Promise((r) => setTimeout(r, 10));
    assert.ok(cachedReq);

    // Override headers must already be lowercased synchronously before wire refresh.
    const preRefresh = cachedReq.headers();
    assert.equal(preRefresh['x-added'], 'added-val');
    assert.equal(preRefresh['X-Added'], undefined);
    assert.equal(preRefresh['x-removed'], undefined);

    // Simulate a late stale pre-route request_started event carrying the deleted header.
    cachedReq._updateFromEvent({
      type: 'request_started',
      request_headers: {
        accept: '*/*',
        'x-keep': 'yes',
        'x-removed': 'must-stay-gone',
      },
    });
    assert.equal(cachedReq.headers()['x-removed'], undefined, 'stale pre-route snapshot must not resurrect deleted header');

    // Now wire refresh completes with browser-attached Cookie and WITHOUT deleted x-removed.
    let refreshPolls = 0;
    cachedReq._setRefreshHeaders(async () => {
      refreshPolls += 1;
      return {
        accept: '*/*',
        'x-keep': 'yes',
        'x-added': 'added-val',
        cookie: 'session=wire-secret',
      };
    });

    const all = await cachedReq.allHeaders();
    assert.equal(refreshPolls, 1, 'loadAllHeaders() must still refresh wire headers when overrideHeaders is set');
    assert.equal(all.cookie, 'session=wire-secret', 'browser-attached cookie must be preserved');
    assert.equal(all['x-added'], 'added-val');
    assert.equal(all['x-keep'], 'yes');
    assert.equal(all['x-removed'], undefined, 'intentionally deleted header must NOT be resurrected from parts.headers()');
    assert.equal(await cachedReq.headerValue('cookie'), 'session=wire-secret');
    assert.equal(await cachedReq.headerValue('x-removed'), null);
  });

  it('falls back to lowercased overrideHeaders when wire refresh returns null', async () => {
    let refreshPolls = 0;
    const req = makeRequest({
      url: () => 'http://127.0.0.1:9999/evicted',
      method: () => 'GET',
      headers: () => ({ accept: '*/*', 'x-removed': 'old' }),
      postData: () => null,
      resourceType: () => 'fetch',
      refreshHeaders: async () => {
        refreshPolls += 1;
        return null;
      },
    });

    req._applyRouteOverrides({ headers: { Accept: '*/*', 'X-New': '1' } });
    const first = await req.allHeaders();
    assert.deepEqual(first, { accept: '*/*', 'x-new': '1' });
    assert.equal(first['x-removed'], undefined);
    assert.equal(refreshPolls, 1);

    // Subsequent calls latch and do not re-poll.
    const second = await req.allHeaders();
    assert.deepEqual(second, { accept: '*/*', 'x-new': '1' });
    assert.equal(refreshPolls, 1);
  });
});

describe('S3 hydrateNavigationNetwork & M3 mouse.click({ delay }) regressions', () => {
  it('stops polling immediately (< 50ms) on SPA replaceState document terminal event and preserves === Response identity', async () => {
    let hydrationPolls = 0;
    const { client } = createFakeClient(({ cmd, args }) => {
      if (cmd === 'get_network') {
        if (args.since_seq === undefined) {
          return [{ seq: 20, kind: { type: 'http_request', url: 'http://127.0.0.1:9999/prev' } }];
        }
        hydrationPolls += 1;
        return [
          {
            seq: 21,
            kind: {
              type: 'request_started',
              request_id: 'spa-doc-1',
              resource_type: 'Document',
              url: 'http://127.0.0.1:9999/initial',
              method: 'GET',
              request_headers: { accept: 'text/html' },
            },
          },
          {
            seq: 22,
            kind: {
              type: 'http_request',
              request_id: 'spa-doc-1',
              resource_type: 'Document',
              url: 'http://127.0.0.1:9999/initial',
              method: 'GET',
              status: 200,
              response_headers: { 'content-type': 'text/html' },
            },
          },
        ];
      }
      if (cmd === 'open') {
        // SPA called history.replaceState(null, '', '/spa-rewritten') during load.
        return { url: 'http://127.0.0.1:9999/spa-rewritten', http_status: 200 };
      }
      if (cmd === 'list_frames') return [];
      return {};
    });

    const page = new PageImpl(client, '/tmp/unused.sock', 'sess-spa', { isPrimary: true });
    const t0 = Date.now();
    await page.goto('http://127.0.0.1:9999/initial');
    const elapsedMs = Date.now() - t0;

    assert.equal(hydrationPolls, 1, 'SPA replaceState must stop after a single hydration poll');
    assert.ok(elapsedMs < 50, `Expected < 50ms hydration on SPA replaceState, got ${elapsedMs}ms`);

    // Verify === Response identity when deliverNetwork processes the same http_request event,
    // AND when hydrateNavigationNetwork re-encounters a request that already has existingResponse().
    const hydratedReq = (page as any).requestsById.get('spa-doc-1') as ManagedRequest | undefined;
    assert.ok(hydratedReq, 'expected spa-doc-1 in requestsById');
    const firstResp = hydratedReq.existingResponse();
    assert.ok(firstResp, 'expected existingResponse() after hydration');

    // Simulate deliverNetwork emitting the same terminal event after hydration.
    let emittedResp: unknown = null;
    (page as any).emitter.addEventListener('response', (r: unknown) => {
      emittedResp = r;
    }, false);
    const sameResp = (page as any).makeNetworkResponse('http://127.0.0.1:9999/initial', 200, {
      type: 'http_request',
      request_id: 'spa-doc-1',
      resource_type: 'Document',
      url: 'http://127.0.0.1:9999/initial',
      method: 'GET',
      status: 200,
      response_headers: { 'content-type': 'text/html' },
    });
    assert.strictEqual(sameResp, firstResp, 'makeNetworkResponse must preserve === Response identity');
    assert.strictEqual(hydratedReq.existingResponse(), firstResp);
    assert.equal(emittedResp, null);

    // Calling hydrateNavigationNetwork again with the same epoch must NOT replace existingResponse().
    const currentEpoch = (page as any).navEpoch as number;
    await (page as any).hydrateNavigationNetwork(20, currentEpoch);
    assert.strictEqual(
      hydratedReq.existingResponse(),
      firstResp,
      'hydrateNavigationNetwork must not replace existingResponse()'
    );
  });

  it('bails immediately when navEpoch advances and does not clobber newer requestNavEpochById', async () => {
    let releaseFirstRead!: () => void;
    const firstReadGate = new Promise<void>((resolve) => {
      releaseFirstRead = resolve;
    });
    const { client } = createFakeClient(async ({ cmd }) => {
      if (cmd === 'get_network') {
        await firstReadGate;
        return [
          {
            seq: 50,
            kind: {
              type: 'http_request',
              request_id: 'newer-doc',
              resource_type: 'Document',
              url: 'http://127.0.0.1:9999/newer',
              method: 'GET',
              status: 200,
            },
          },
        ];
      }
      return {};
    });

    const page = new PageImpl(client, '/tmp/unused.sock', 'sess-epoch', { isPrimary: true });
    page.setKnownUrl('http://127.0.0.1:9999/older');
    (page as any).navEpoch = 1;

    // Start hydration for epoch 1 (stalls on get_network).
    const staleHydration = (page as any).hydrateNavigationNetwork(40, 1);

    // A newer navigation (epoch 2) starts and records 'newer-doc' under epoch 2.
    (page as any).navEpoch = 2;
    (page as any).requestNavEpochById.set('newer-doc', 2);

    releaseFirstRead();
    await staleHydration;

    assert.equal(
      (page as any).requestNavEpochById.get('newer-doc'),
      2,
      'stale epoch-1 hydration must not clobber epoch-2 requestNavEpochById'
    );
  });

  it('page.mouse.click({ delay }) syncs page.url() from mouse_up ack message', async () => {
    const { client, calls } = createFakeClient(({ cmd }) => {
      if (cmd === 'mouse_up') {
        return { message: 'http://127.0.0.1:9999/navigated-via-delayed-click' };
      }
      return {};
    });
    const page = new PageImpl(client, '/tmp/unused.sock', 'sess-mouse', { isPrimary: true });
    await page.mouse.click(12, 34, { delay: 5 });
    assert.equal(page.url(), 'http://127.0.0.1:9999/navigated-via-delayed-click');
    assert.deepEqual(
      calls.map((c) => c.cmd),
      ['mouse_move', 'mouse_down', 'mouse_up']
    );
  });
});
