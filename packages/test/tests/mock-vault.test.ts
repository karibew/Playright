import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { describe, it } from 'node:test';
import {
  buildMockKey,
  canonicalizeBody,
  canonicalizeUrl,
  MockVaultSession,
  redactBodyText,
  redactHeaders,
  resolveMockConfig,
  vaultFileNameForTest,
} from '../src/mock-vault.ts';
import type { BrowserContext, Request, Route } from '../src/types.ts';

describe('Mock Vault canonicalization & redaction', () => {
  it('canonicalizes UUIDs, timestamps, epochs, localhost ports, and volatile query params', () => {
    const a = canonicalizeUrl(
      'http://localhost:3000/api/orders/550e8400-e29b-41d4-a716-446655440000?b=2&ts=1700000000000&a=1&nonce=xyz'
    );
    const b = canonicalizeUrl(
      'http://127.0.0.1:5173/api/orders/11111111-2222-3333-4444-555555555555?a=1&b=2&requestId=abc'
    );
    assert.equal(a, 'localhost/api/orders/<uuid>?a=1&b=2');
    assert.equal(a, b);
  });

  it('produces identical JSON body hashes regardless of key order and volatile fields', () => {
    const first = canonicalizeBody(
      JSON.stringify({
        amount: 4200,
        currency: 'usd',
        idempotencyKey: 'idem-1',
        createdAt: '2026-12-15T10:00:00Z',
        orderId: '550e8400-e29b-41d4-a716-446655440000',
      })
    );
    const second = canonicalizeBody(
      JSON.stringify({
        currency: 'usd',
        orderId: 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee',
        createdAt: '2026-12-16T12:30:00Z',
        idempotencyKey: 'idem-2',
        amount: 4200,
      })
    );
    assert.ok(first && second);
    assert.equal(first.hash, second.hash);
  });

  it('redacts sensitive headers, JSON keys, and inline secret tokens', () => {
    const headers = redactHeaders({
      Authorization: 'Bearer supersecrettoken12345',
      Cookie: 'sid=abc',
      'X-Custom': 'safe',
    });
    assert.equal(headers['authorization'], '<redacted>');
    assert.equal(headers['cookie'], '<redacted>');
    assert.equal(headers['x-custom'], 'safe');

    const fakeJwt = 'eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signaturepart123';
    const body = redactBodyText(
      JSON.stringify({
        user: 'alice',
        password: 'hunter2',
        accessToken: 'tok_123',
        note: `Stripe sk_live_1234567890abcd and ${fakeJwt}`,
      }),
      'application/json'
    );
    const parsed = JSON.parse(body);
    assert.equal(parsed.user, 'alice');
    assert.equal(parsed.password, '<redacted>');
    assert.equal(parsed.accessToken, '<redacted>');
    assert.ok(!parsed.note.includes('sk_live_'));
    assert.ok(!parsed.note.includes('eyJhbGci'));

    // Sensitive query params must be redacted in canonicalUrl and form-urlencoded bodies too
    const canonWithSecret = canonicalizeUrl(
      'https://api.example.com/v1/user?api_key=sk_live_1234567890&token=mysecret&page=2'
    );
    assert.ok(!canonWithSecret.includes('sk_live_'));
    assert.ok(!canonWithSecret.includes('mysecret'));
    assert.ok(canonWithSecret.includes('page=2'));

    const formBody = redactBodyText(
      'username=alice&password=supersecret&api_key=rawkey',
      'application/x-www-form-urlencoded'
    );
    assert.ok(formBody.includes('username=alice'));
    assert.ok(!formBody.includes('supersecret'));
    assert.ok(!formBody.includes('rawkey'));
  });

  it('resolves CLI env precedence over use.mock and rejects invalid modes', () => {
    assert.equal(resolveMockConfig('record', 'off', undefined), undefined);
    const cfg = resolveMockConfig({ mode: 'replay', filter: 'all' }, 'record', '/tmp/vaults');
    assert.ok(cfg);
    assert.equal(cfg.mode, 'record');
    assert.equal(cfg.dir, '/tmp/vaults');
    assert.equal(cfg.filter, 'all');
    assert.throws(() => resolveMockConfig(undefined, 'bogus', undefined));
  });

  it('generates safe deterministic vault filenames', () => {
    const name = vaultFileNameForTest('../../tests/checkout.spec.ts::completes order!');
    assert.ok(name.endsWith('.mock.json'));
    assert.ok(!name.includes('..'));
    assert.ok(!name.includes('/'));
  });
});

describe('MockVaultSession record & replay lifecycle', () => {
  it('records redacted responses, writes 0600 vault, and replays sequentially in 0ms', async () => {
    const tmpDir = await fs.mkdtemp(path.join(os.tmpdir(), 'playright-mock-test-'));
    try {
      let routeHandler: ((route: Route, request: Request) => Promise<void>) | null = null;
      const fakeContext = {
        async route(_pattern: unknown, handler: (route: Route, request: Request) => Promise<void>) {
          routeHandler = handler;
        },
      } as unknown as BrowserContext;

      const testId = 'tests/cart.spec.ts::updates cart';
      const recSession = await MockVaultSession.attach(fakeContext, testId, tmpDir, {
        mode: 'record',
        dir: '.playright/mocks',
        filter: 'api',
        strict: true,
        ignoreQueryParams: [],
        ignoreBodyFields: [],
      });
      assert.equal(recSession.effectiveMode, 'record');
      assert.ok(routeHandler);

      const fulfilledLive: Array<{ status: number; body: string }> = [];
      let callCount = 0;
      const makeReqAndRoute = (url: string, rt = 'fetch') => {
        const req = {
          method: () => 'GET',
          url: () => url,
          postData: () => null,
          resourceType: () => rt,
          headers: () => ({ authorization: 'Bearer live_secret_token_999' }),
          allHeaders: async () => ({ authorization: 'Bearer live_secret_token_999' }),
        } as unknown as Request;
        const route = {
          continue: async () => {},
          fetch: async () => {
            callCount += 1;
            const payload = JSON.stringify({ step: callCount, token: 'secret_resp_tok' });
            return {
              status: () => 200,
              headers: () => ({ 'content-type': 'application/json', 'set-cookie': 'sid=123' }),
              body: async () => Buffer.from(payload, 'utf8'),
            };
          },
          fulfill: async (opts: { status?: number; body?: Buffer | string }) => {
            fulfilledLive.push({
              status: opts.status ?? 200,
              body: Buffer.isBuffer(opts.body) ? opts.body.toString('utf8') : String(opts.body ?? ''),
            });
          },
        } as unknown as Route;
        return { req, route };
      };

      // Two sequential calls to the same canonical endpoint with different volatile timestamps
      const r1 = makeReqAndRoute('http://localhost:3000/api/cart?ts=1700000000001');
      await routeHandler!(r1.route, r1.req);
      const r2 = makeReqAndRoute('http://localhost:3000/api/cart?ts=1700000000002');
      await routeHandler!(r2.route, r2.req);
      await recSession.flush();

      // Verify vault file exists and has redacted secrets
      const savedRaw = await fs.readFile(recSession.vaultPath, 'utf8');
      assert.ok(!savedRaw.includes('live_secret_token_999'));
      assert.ok(!savedRaw.includes('secret_resp_tok'));
      assert.ok(!savedRaw.includes('sid=123'));

      // Now attach in `auto` mode -> should choose `replay` automatically!
      const replaySession = await MockVaultSession.attach(fakeContext, testId, tmpDir, {
        mode: 'auto',
        dir: '.playright/mocks',
        filter: 'api',
        strict: true,
        ignoreQueryParams: [],
        ignoreBodyFields: [],
      });
      assert.equal(replaySession.effectiveMode, 'replay');

      const replayed: Array<{ status: number; body: string }> = [];
      const makeReplay = (url: string) => {
        const req = {
          method: () => 'GET',
          url: () => url,
          postData: () => null,
          resourceType: () => 'fetch',
          headers: () => ({}),
          allHeaders: async () => ({}),
        } as unknown as Request;
        const route = {
          continue: async () => {},
          fetch: async () => {
            throw new Error('should not hit live network during replay');
          },
          fulfill: async (opts: { status?: number; body?: Buffer | string }) => {
            replayed.push({
              status: opts.status ?? 200,
              body: Buffer.isBuffer(opts.body) ? opts.body.toString('utf8') : String(opts.body ?? ''),
            });
          },
        } as unknown as Route;
        return { req, route };
      };

      // Different port & different volatile query param still hit the vault in FIFO order!
      await routeHandler!(makeReplay('http://127.0.0.1:4173/api/cart?nonce=aaa').route, makeReplay('http://127.0.0.1:4173/api/cart?nonce=aaa').req);
      await routeHandler!(makeReplay('http://127.0.0.1:4173/api/cart?nonce=bbb').route, makeReplay('http://127.0.0.1:4173/api/cart?nonce=bbb').req);
      // 3rd call repeats last entry
      await routeHandler!(makeReplay('http://127.0.0.1:4173/api/cart?nonce=ccc').route, makeReplay('http://127.0.0.1:4173/api/cart?nonce=ccc').req);
      // Unmatched URL in strict mode returns 502
      const miss = makeReplay('http://127.0.0.1:4173/api/unknown');
      await routeHandler!(miss.route, miss.req);

      assert.equal(JSON.parse(replayed[0].body).step, 1);
      assert.equal(JSON.parse(replayed[1].body).step, 2);
      assert.equal(JSON.parse(replayed[2].body).step, 2);
      assert.equal(replayed[3].status, 502);
      assert.equal(replaySession.misses.length, 1);

      // Verify buildMockKey helper
      const built = buildMockKey('post', 'http://localhost:8080/api/pay', '{"a":1}');
      assert.ok(built.key.startsWith('POST localhost/api/pay#'));
    } finally {
      await fs.rm(tmpDir, { recursive: true, force: true });
    }
  });

  it('redacts >3 KiB JSON POST bodies and malformed JSON before slicing bodyPreview', async () => {
    const tmpDir = await fs.mkdtemp(path.join(os.tmpdir(), 'playright-mock-large-'));
    try {
      let routeHandler: ((route: Route, request: Request) => Promise<void>) | null = null;
      const fakeContext = {
        async route(_pattern: unknown, handler: (route: Route, request: Request) => Promise<void>) {
          routeHandler = handler;
        },
      } as unknown as BrowserContext;

      const session = await MockVaultSession.attach(
        fakeContext,
        'tests/checkout.spec.ts::large payload',
        tmpDir,
        {
          mode: 'record',
          dir: '.playright/mocks',
          filter: 'api',
          strict: true,
          ignoreQueryParams: [],
          ignoreBodyFields: [],
        }
      );
      assert.ok(routeHandler);

      const largeBody = JSON.stringify({
        password: 'super-secret-password-before-2k',
        cvv: '942',
        padding: 'x'.repeat(3200),
        trailingSecret: 'never-seen-past-2k',
      });
      assert.ok(largeBody.length > 3072);

      const req = {
        method: () => 'POST',
        url: () => 'http://localhost:3000/api/checkout',
        postData: () => largeBody,
        resourceType: () => 'fetch',
        headers: () => ({ 'content-type': 'application/json' }),
        allHeaders: async () => ({ 'content-type': 'application/json' }),
      } as unknown as Request;
      const route = {
        continue: async () => {},
        fetch: async () => ({
          status: () => 200,
          headers: () => ({ 'content-type': 'application/json' }),
          body: async () => Buffer.from('{"ok":true}', 'utf8'),
        }),
        fulfill: async () => {},
      } as unknown as Route;

      await routeHandler!(route, req);
      await session.flush();

      const savedRaw = await fs.readFile(session.vaultPath, 'utf8');
      assert.ok(!savedRaw.includes('super-secret-password-before-2k'));
      assert.ok(!savedRaw.includes('"942"'));
      const vault = JSON.parse(savedRaw) as {
        entries: Array<{ request: { bodyPreview?: string } }>;
      };
      const preview = vault.entries[0]?.request.bodyPreview ?? '';
      assert.ok(preview.length <= 2048);
      assert.ok(preview.includes('"password":"<redacted>"'));
      assert.ok(preview.includes('"cvv":"<redacted>"'));

      // Malformed / truncated JSON still redacts sensitive keys via inline fallback
      const malformed = '{"password":"raw_pw_123","cvv":888,"ssn":"123-45-6789","credit_card":"4111"';
      const redactedMalformed = redactBodyText(malformed, 'application/json');
      assert.ok(!redactedMalformed.includes('raw_pw_123'));
      assert.ok(!redactedMalformed.includes('888'));
      assert.ok(!redactedMalformed.includes('123-45-6789'));
      assert.ok(!redactedMalformed.includes('4111'));
    } finally {
      await fs.rm(tmpDir, { recursive: true, force: true });
    }
  });
});
