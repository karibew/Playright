import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { SUPPORTED_OPTIONS, assertSupportedOptions } from '../src/optionGuard.ts';
import { BrowserContextImpl } from '../src/browserContext.ts';
import type { PageImpl } from '../src/page.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const dtsPath = path.resolve(__dirname, '../dist/index.d.ts');

test('T3A-3 optionGuard accepts permissions, acceptDownloads, and proxy on browser.newContext', () => {
  const allowed = SUPPORTED_OPTIONS['browser.newContext'];
  assert.ok(allowed.includes('permissions'));
  assert.ok(allowed.includes('acceptDownloads'));
  assert.ok(allowed.includes('proxy'));

  assert.doesNotThrow(() =>
    assertSupportedOptions('browser.newContext', {
      permissions: ['clipboard-read'],
      acceptDownloads: false,
      proxy: { server: 'http://127.0.0.1:8080', bypass: 'localhost', username: 'u', password: 'p' },
    })
  );
  assert.throws(
    () => assertSupportedOptions('browser.newContext', { proxy: { server: 'http://127.0.0.1:8080' }, bogusKey: 1 }),
    /unsupported option "bogusKey" in browser\.newContext\(\)/
  );
});

test('T3A-3 BrowserContextImpl.setHTTPCredentials sends context_set_http_credentials with creds or null', async () => {
  const sent: Array<{ sessionId: string; cmd: string; payload: unknown }> = [];
  const fakePage = {
    sessionId: 'sess-t3a3',
    socketPath: '/tmp/unused.sock',
    initOptions: {},
    videoHandle: () => null,
    isClosed: () => false,
    on: () => undefined,
    setBrowserContext: () => undefined,
    client: {
      send: async (sessionId: string, cmd: string, payload: unknown) => {
        sent.push({ sessionId, cmd, payload });
        return { status: 'ok', data: { kind: 'ack', payload: { message: 'ok' } } };
      },
    },
    attachContext: () => undefined,
  } as unknown as PageImpl;

  const ctx = new BrowserContextImpl(fakePage);
  await ctx.setHTTPCredentials({ username: 'alice', password: 'secret', send: 'always' });
  await ctx.setHTTPCredentials(null);

  assert.deepEqual(sent, [
    {
      sessionId: 'sess-t3a3',
      cmd: 'context_set_http_credentials',
      payload: {
        http_credentials: { username: 'alice', password: 'secret', send: 'always' },
      },
    },
    {
      sessionId: 'sess-t3a3',
      cmd: 'context_set_http_credentials',
      payload: {
        http_credentials: null,
      },
    },
  ]);
});

test('T3A-3 dist/index.d.ts declares setHTTPCredentials and newContext options', () => {
  const dts = fs.readFileSync(dtsPath, 'utf8');
  assert.match(dts, /setHTTPCredentials\(httpCredentials:\s*HttpCredentials\s*\|\s*null\):\s*Promise<void>;/);
  assert.match(dts, /permissions\?:\s*string\[\];/);
  assert.match(dts, /acceptDownloads\?:\s*boolean;/);
  assert.match(dts, /proxy\?:\s*ProxySettings;/);
});
