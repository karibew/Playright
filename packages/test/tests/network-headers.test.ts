import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import {
  buildDocumentResponse,
  dispatchRouteIntercept,
  makeRequest,
} from '../src/networkTypes.ts';
import type { ManagedRequest } from '../src/networkTypes.ts';

describe('networkTypes header settlement and abort fast paths', () => {
  it('route.abort("aborted") settles headers immediately with zero refreshHeaders polls', async () => {
    let refreshPolls = 0;
    const req: ManagedRequest = makeRequest({
      url: () => 'http://127.0.0.1:39978/aborted',
      method: () => 'GET',
      headers: () => ({ 'x-init': 'yes' }),
      postData: () => null,
      resourceType: () => 'fetch',
      refreshHeaders: async () => {
        refreshPolls += 1;
        return null;
      },
    });

    let resolveDone!: () => void;
    const routeDone = new Promise<void>((r) => {
      resolveDone = r;
    });

    dispatchRouteIntercept(
      {
        routeClient: {
          send: async () => ({ ok: true, data: {} }),
        } as any,
        socketPath: '/tmp/unused.sock',
        sessionId: 'sess-1',
        browserContext: { engineName: 'chromium' } as any,
        handlerChain: () => [
          {
            matcher: () => true,
            cdpPattern: '*',
            handler: async (route) => {
              // Inside route handler: paused, 0 polls
              const inside = await route.request().allHeaders();
              assert.equal(inside['x-init'], 'yes');
              assert.equal(refreshPolls, 0);
              await route.abort('aborted');
              resolveDone();
            },
          },
        ],
        resolveRequest: () => req,
      },
      {
        intercept_id: 'ic-1',
        url: 'http://127.0.0.1:39978/aborted',
        method: 'GET',
        resource_type: 'Fetch',
        headers: { 'x-init': 'yes' },
        request_id: 'req-1',
      }
    );

    await routeDone;
    // Wait a microtask turn for dispatchRouteIntercept's `finally` (`_setPausedInRoute(false)`).
    await new Promise((r) => setTimeout(r, 10));

    assert.equal((await req.allHeaders())['x-init'], 'yes');
    assert.equal(await req.headerValue('x-init'), 'yes');
    assert.deepEqual(await req.headerValues('x-init'), ['yes']);
    assert.equal((await req.headersArray()).length, 1);
    assert.equal(
      refreshPolls,
      0,
      'route.abort("aborted") must settle headers so post-abort header calls do not poll 500ms each'
    );
  });

  it('buildDocumentResponse latches resHeadersSettled on null refresh so repeated calls do not re-poll', async () => {
    let resPolls = 0;
    const docResp = buildDocumentResponse(
      'http://127.0.0.1:39978/page',
      200,
      async () => '<html></html>',
      async () => '',
      undefined,
      undefined,
      async () => {
        resPolls += 1;
        return null;
      },
      async () => null
    );
    assert.ok(docResp);
    assert.deepEqual(await docResp.allHeaders(), {});
    assert.equal(await docResp.headerValue('content-type'), null);
    assert.deepEqual(await docResp.headerValues('content-type'), []);
    assert.deepEqual(await docResp.headersArray(), []);
    assert.equal(
      resPolls,
      1,
      'buildDocumentResponse must latch resHeadersSettled when refreshResponseHeaders returns null'
    );
  });

  it('makeRequest latches headersSettled after null refresh when unpaused, but skips polling while paused', async () => {
    let polls = 0;
    const req = makeRequest({
      url: () => 'http://127.0.0.1:39978/evicted',
      method: () => 'GET',
      headers: () => ({ 'x-a': '1' }),
      postData: () => null,
      resourceType: () => 'fetch',
      refreshHeaders: async () => {
        polls += 1;
        return null;
      },
    });

    req._setPausedInRoute(true);
    assert.equal((await req.allHeaders())['x-a'], '1');
    assert.equal(polls, 0, 'paused route request must not poll refreshHeaders');

    req._setPausedInRoute(false);
    assert.equal((await req.allHeaders())['x-a'], '1');
    assert.equal(await req.headerValue('x-a'), '1');
    assert.deepEqual(await req.headersArray(), [{ name: 'x-a', value: '1' }]);
    assert.equal(polls, 1, 'unpaused null refresh must latch headersSettled so repeated calls do not re-stall');
  });

  it('pass-through route.continue() retains cookie on buildDocumentResponse().request().allHeaders()', async () => {
    let cachedReq: ManagedRequest | undefined;
    let routeDone!: () => void;
    const finished = new Promise<void>((r) => {
      routeDone = r;
    });

    dispatchRouteIntercept(
      {
        routeClient: {
          send: async () => ({ ok: true, data: {} }),
        } as any,
        socketPath: '/tmp/unused.sock',
        sessionId: 'sess-1',
        browserContext: { engineName: 'chromium' } as any,
        handlerChain: () => [
          {
            matcher: () => true,
            cdpPattern: '*',
            handler: async (route) => {
              await route.continue();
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
        intercept_id: 'ic-pass',
        url: 'http://127.0.0.1:39978/doc',
        method: 'GET',
        resource_type: 'Document',
        headers: { accept: 'text/html' },
        request_id: 'req-pass',
      }
    );

    await finished;
    await new Promise((r) => setTimeout(r, 10));
    assert.ok(cachedReq);

    let refreshCalled = 0;
    const docResp = buildDocumentResponse(
      'http://127.0.0.1:39978/doc',
      200,
      async () => '<html></html>',
      async () => '',
      undefined,
      cachedReq,
      async () => ({ 'content-type': 'text/html' }),
      async () => {
        refreshCalled += 1;
        return { accept: 'text/html', cookie: 'a=1; b=2' };
      }
    );
    assert.ok(docResp);
    assert.equal(docResp.request(), cachedReq);
    const hdrs = await docResp.request().allHeaders();
    assert.equal(refreshCalled, 1, 'buildDocumentResponse must wire refreshRequestHeaders onto fallback request');
    assert.equal(hdrs.cookie, 'a=1; b=2');
    assert.equal(await docResp.request().headerValue('cookie'), 'a=1; b=2');
  });

  it('late pre-mutation request_started snapshot does not overwrite already-settled cookie headers', async () => {
    const req = makeRequest({
      url: () => 'http://127.0.0.1:39978/api',
      method: () => 'GET',
      headers: () => ({ accept: 'application/json' }),
      postData: () => null,
      resourceType: () => 'fetch',
      refreshHeaders: async () => ({ accept: 'application/json', cookie: 'a=1; b=2' }),
    });

    const first = await req.allHeaders();
    assert.equal(first.cookie, 'a=1; b=2');

    // Simulate a concurrent networkFeed poll delivering an older pre-mutation request_started snapshot.
    req._updateFromEvent({
      type: 'request_started',
      request_headers: { accept: 'application/json' },
    });

    const second = await req.allHeaders();
    assert.equal(
      second.cookie,
      'a=1; b=2',
      'stale request_started snapshot without request_headers_complete must not clobber settled cookie'
    );
    assert.equal(await req.headerValue('cookie'), 'a=1; b=2');
  });
});
