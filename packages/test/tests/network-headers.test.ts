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
});
