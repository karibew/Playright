import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';

import {
  chromium,
  discoverCdpWebSocketUrl,
  firefox,
  normalizeAndValidateWsPath,
  parseConnectEndpoint,
  validateCdpHeaders,
  webkit,
} from '../src/browser.ts';
import { BrowserContextImpl } from '../src/browserContext.ts';
import {
  DaemonSocketClient,
  PlayRightRpcError,
  TimeoutError,
  registerDaemonEndpoint,
  unregisterDaemonEndpoint,
} from '../src/ipc.ts';
import { assertSupportedOptions } from '../src/optionGuard.ts';
import { PageImpl } from '../src/page.ts';

async function listenHttpServer(server) {
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', () => resolve());
  });
  const addr = server.address();
  return { host: '127.0.0.1', port: addr.port };
}

async function closeHttpServer(server) {
  server.closeAllConnections?.();
  await new Promise((resolve) => server.close(() => resolve()));
}

/**
 * Starts a minimal mock PlayRight daemon speaking the length-prefixed JSON protocol over TCP
 * (with AuthHandshake) or UDS (without AuthHandshake).
 */
async function startMockDaemonServer({ kind, token, serverEngine = 'chromium', onCommand }) {
  const receivedCommands = [];
  const sockets = new Set();

  const sendFrame = (sock, obj) => {
    const json = JSON.stringify(obj);
    const len = Buffer.byteLength(json, 'utf8');
    const buf = Buffer.allocUnsafe(4 + len);
    buf.writeUInt32LE(len, 0);
    buf.write(json, 4, len, 'utf8');
    sock.write(buf);
  };

  const server = net.createServer((sock) => {
    sockets.add(sock);
    sock.on('close', () => sockets.delete(sock));
    let buf = Buffer.alloc(0);
    let negotiated = false;
    let authed = kind === 'uds';

    sock.on('data', (chunk) => {
      buf = Buffer.concat([buf, chunk]);
      if (!negotiated) {
        if (buf.length < 1) return;
        assert.equal(buf[0], 0x4a, 'expected JSON framing byte 0x4A');
        buf = buf.subarray(1);
        negotiated = true;
      }
      while (buf.length >= 4) {
        const frameLen = buf.readUInt32LE(0);
        if (buf.length < 4 + frameLen) break;
        const payload = buf.subarray(4, 4 + frameLen).toString('utf8');
        buf = buf.subarray(4 + frameLen);
        const msg = JSON.parse(payload);
        if (!authed) {
          if (msg.token === token) {
            authed = true;
            sendFrame(sock, { ok: true });
          } else {
            sendFrame(sock, { ok: false, error: 'invalid token' });
            sock.end();
            return;
          }
          continue;
        }
        const cmdType = msg.command?.type;
        receivedCommands.push(cmdType);
        if (onCommand) {
          const custom = onCommand(msg, sock);
          if (custom !== undefined) {
            sendFrame(sock, custom);
            continue;
          }
        }
        if (cmdType === 'status') {
          sendFrame(sock, {
            protocol_version: 1,
            request_id: msg.request_id,
            session_id: msg.session_id,
            status: 'ok',
            elapsed_ms: 1,
            data: {
              kind: 'status',
              payload: {
                launch_info: { server_engine: serverEngine },
              },
            },
          });
        } else if (cmdType === 'lease_test_context') {
          sendFrame(sock, {
            protocol_version: 1,
            request_id: msg.request_id,
            session_id: msg.session_id,
            status: 'ok',
            elapsed_ms: 1,
            data: {
              kind: 'lease_test_context',
              payload: {
                session_id: 'mock-session-1',
                viewport: { width: 1280, height: 720 },
                browser_version: 'MockChromium/136.0',
              },
            },
          });
        } else if (cmdType === 'release_test_context') {
          sendFrame(sock, {
            protocol_version: 1,
            request_id: msg.request_id,
            session_id: msg.session_id,
            status: 'ok',
            elapsed_ms: 1,
            data: { kind: 'ok', payload: null },
          });
        } else {
          sendFrame(sock, {
            protocol_version: 1,
            request_id: msg.request_id,
            session_id: msg.session_id,
            status: 'ok',
            elapsed_ms: 1,
            data: { kind: 'ok', payload: { echo: cmdType } },
          });
        }
      }
    });
  });

  let listenInfo;
  if (kind === 'tcp') {
    await new Promise((resolve, reject) => {
      server.once('error', reject);
      server.listen(0, '127.0.0.1', () => resolve());
    });
    const addr = server.address();
    listenInfo = { host: '127.0.0.1', port: addr.port };
  } else {
    const tmpDir = await fs.mkdtemp(path.join(os.tmpdir(), 'pr-mock-'));
    const sockPath = path.join(tmpDir, 'mock.sock');
    await new Promise((resolve, reject) => {
      server.once('error', reject);
      server.listen(sockPath, () => resolve());
    });
    listenInfo = { tmpDir, sockPath };
  }

  return {
    ...listenInfo,
    receivedCommands,
    dropAllClients() {
      for (const s of sockets) s.destroy();
    },
    async close() {
      for (const s of sockets) s.destroy();
      await new Promise((resolve) => server.close(() => resolve()));
      if (listenInfo.tmpDir) {
        await fs.rm(listenInfo.tmpDir, { recursive: true, force: true }).catch(() => undefined);
      }
    },
  };
}

test('optionGuard: Wave 3 methods accept supported options and reject unsupported options (including exposeNetwork)', () => {
  assert.doesNotThrow(() =>
    assertSupportedOptions('browserType.launchPersistentContext', {
      headless: true,
      viewport: null,
      extraHTTPHeaders: { 'x-test': '1' },
      slowMo: 10,
    })
  );
  assert.throws(
    () => assertSupportedOptions('browserType.launchPersistentContext', { chromiumSandbox: true }),
    /unsupported option "chromiumSandbox" in browserType\.launchPersistentContext\(\)/
  );

  assert.doesNotThrow(() =>
    assertSupportedOptions('browserType.launchServer', {
      host: '127.0.0.1',
      port: 0,
      wsPath: '/my-path',
      headless: true,
    })
  );
  assert.throws(
    () => assertSupportedOptions('browserType.launchServer', { slowMo: 50 }),
    /unsupported option "slowMo" in browserType\.launchServer\(\)/
  );

  assert.doesNotThrow(() =>
    assertSupportedOptions('browserType.connect', {
      headers: { authorization: 'Bearer abc' },
      slowMo: 5,
      timeout: 5000,
    })
  );
  assert.throws(
    () => assertSupportedOptions('browserType.connect', { exposeNetwork: '<loopback>' }),
    /unsupported option "exposeNetwork" in browserType\.connect\(\)/
  );

  assert.doesNotThrow(() =>
    assertSupportedOptions('browserType.connectOverCDP', {
      endpointURL: 'http://127.0.0.1:9222',
      headers: { 'x-auth': 'token' },
      slowMo: 0,
      timeout: 5000,
      isLocal: true,
    })
  );
  assert.throws(
    () => assertSupportedOptions('browserType.connectOverCDP', { logger: {} }),
    /unsupported option "logger" in browserType\.connectOverCDP\(\)/
  );
});

test('UnsupportedByEngine: firefox.*, webkit.launchPersistentContext, webkit.connectOverCDP, and webkit.launchServer Chromium-only opts', async () => {
  const isUnsupported = (err) => err instanceof PlayRightRpcError && err.code === 'UnsupportedByEngine';

  await assert.rejects(() => firefox.launchPersistentContext('/tmp/p'), isUnsupported);
  await assert.rejects(() => firefox.launchServer(), isUnsupported);
  await assert.rejects(() => firefox.connect('ws://127.0.0.1:9444/secret'), isUnsupported);
  await assert.rejects(() => firefox.connectOverCDP('http://127.0.0.1:9222'), isUnsupported);

  await assert.rejects(() => webkit.launchPersistentContext('/tmp/p'), isUnsupported);
  await assert.rejects(() => webkit.connectOverCDP('http://127.0.0.1:9222'), isUnsupported);
  await assert.rejects(() => webkit.launchServer({ args: ['--no-sandbox'] }), isUnsupported);
  await assert.rejects(() => webkit.launchServer({ channel: 'chrome' }), isUnsupported);
});

test('parseConnectEndpoint & normalizeAndValidateWsPath: parsing, auth fallbacks, validation, and token redaction', async () => {
  // Default wsPath generation: 256-bit hex token.
  const def = normalizeAndValidateWsPath();
  assert.match(def.wsPath, /^\/[0-9a-f]{64}$/);
  assert.equal(def.token, def.wsPath.slice(1));

  // Custom wsPath normalization.
  assert.deepEqual(normalizeAndValidateWsPath('my-custom-path'), {
    wsPath: '/my-custom-path',
    token: 'my-custom-path',
  });
  assert.deepEqual(normalizeAndValidateWsPath('/team/secret-123'), {
    wsPath: '/team/secret-123',
    token: 'team/secret-123',
  });

  // Invalid wsPath rejection.
  for (const bad of ['', '/', '/a b', '/a?b=1', '/a#frag', '/a/../b', '/a//b', '/a\nb', '/a\\b']) {
    assert.throws(() => normalizeAndValidateWsPath(bad), /wsPath/);
  }

  // ws:// with path token.
  const parsedWs = parseConnectEndpoint('ws://127.0.0.1:9444/super-secret-token-xyz');
  assert.deepEqual(parsedWs, {
    host: '127.0.0.1',
    port: 9444,
    token: 'super-secret-token-xyz',
    displayUrl: 'ws://127.0.0.1:9444',
  });
  assert.ok(!parsedWs.displayUrl.includes('super-secret-token-xyz'));

  // IPv6 ws:// with header fallback.
  const parsedIpv6 = parseConnectEndpoint('ws://[::1]:9555', {
    Authorization: 'Bearer header-secret-123',
  });
  assert.deepEqual(parsedIpv6, {
    host: '::1',
    port: 9555,
    token: 'header-secret-123',
    displayUrl: 'ws://[::1]:9555',
  });

  // ws:// with x-playright-token header fallback.
  const parsedXHeader = parseConnectEndpoint('ws://127.0.0.1:9555/', {
    'X-PlayRight-Token': 'x-header-secret',
  });
  assert.equal(parsedXHeader.token, 'x-header-secret');

  // tcp:// with header auth fallback, env token, and token file.
  const parsedTcpHeader = parseConnectEndpoint('tcp://127.0.0.1:9444', {
    'x-playright-token': 'tcp-header-tok',
  });
  assert.equal(parsedTcpHeader.token, 'tcp-header-tok');
  assert.equal(parsedTcpHeader.displayUrl, 'tcp://127.0.0.1:9444');

  const prevToken = process.env.PLAYRIGHT_REMOTE_TOKEN;
  const prevTokenFile = process.env.PLAYRIGHT_REMOTE_TOKEN_FILE;
  const tmpDir = await fs.mkdtemp(path.join(os.tmpdir(), 'pr-tok-'));
  const tokFile = path.join(tmpDir, 'token');
  await fs.writeFile(tokFile, 'file-secret-tok\n', 'utf8');
  try {
    delete process.env.PLAYRIGHT_REMOTE_TOKEN_FILE;
    process.env.PLAYRIGHT_REMOTE_TOKEN = 'env-secret-tok';
    assert.equal(parseConnectEndpoint('tcp://127.0.0.1:9444').token, 'env-secret-tok');

    process.env.PLAYRIGHT_REMOTE_TOKEN_FILE = tokFile;
    assert.equal(parseConnectEndpoint('tcp://127.0.0.1:9444').token, 'file-secret-tok');

    delete process.env.PLAYRIGHT_REMOTE_TOKEN_FILE;
    delete process.env.PLAYRIGHT_REMOTE_TOKEN;
    assert.throws(() => parseConnectEndpoint('tcp://127.0.0.1:9444'), /requires an authentication token/);
  } finally {
    if (prevToken === undefined) delete process.env.PLAYRIGHT_REMOTE_TOKEN;
    else process.env.PLAYRIGHT_REMOTE_TOKEN = prevToken;
    if (prevTokenFile === undefined) delete process.env.PLAYRIGHT_REMOTE_TOKEN_FILE;
    else process.env.PLAYRIGHT_REMOTE_TOKEN_FILE = prevTokenFile;
    await fs.rm(tmpDir, { recursive: true, force: true });
  }

  // Token redaction: errors must NEVER leak the secret token in the URL.
  const secret = 'TOP_SECRET_DO_NOT_LEAK_987654321';
  for (const badUrl of [
    `wss://127.0.0.1:9444/${secret}`,
    `http://127.0.0.1:9444/${secret}`,
    `ws://user:${secret}@127.0.0.1:9444/path`,
    `ws://127.0.0.1:notaport/${secret}`,
  ]) {
    assert.throws(
      () => parseConnectEndpoint(badUrl),
      (err) => {
        assert.ok(err instanceof Error);
        assert.ok(!err.message.includes(secret), `Error leaked secret: ${err.message}`);
        return true;
      }
    );
  }
});

test('connectOverCDP discovery: HTTP /json/version, header forwarding, loopback rewrite, timeout, 1 MiB cap, and header/scheme validation', async () => {
  // Invalid schemes and headers.
  await assert.rejects(
    () => discoverCdpWebSocketUrl('ftp://127.0.0.1:9222', {}, undefined),
    /unsupported protocol "ftp:"/
  );
  await assert.rejects(
    () => discoverCdpWebSocketUrl('file:///etc/passwd', {}, undefined),
    /unsupported protocol "file:"/
  );
  assert.throws(() => validateCdpHeaders({ 'Bad Header': 'val' }), /invalid HTTP header name/);
  assert.throws(() => validateCdpHeaders({ 'X-Test': 'line1\r\nInjected: 1' }), /disallowed control/);
  assert.throws(() => validateCdpHeaders({ 'X-Test': 'null\0byte' }), /disallowed control/);
  assert.throws(() => validateCdpHeaders({ 'X-Test': 'emoji-\u2603' }), /non-Latin-1/);

  // Direct ws:// / wss:// passthrough.
  assert.equal(
    await discoverCdpWebSocketUrl('ws://127.0.0.1:9222/devtools/browser/abc', {}, undefined),
    'ws://127.0.0.1:9222/devtools/browser/abc'
  );

  // Mock HTTP /json/version server.
  let seenHeaders = null;
  let seenPath = null;
  const server = http.createServer((req, res) => {
    seenHeaders = req.headers;
    seenPath = req.url;
    if (req.url === '/slow/json/version') {
      // Never respond so timeout triggers.
      return;
    }
    if (req.url === '/huge/json/version') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end('x'.repeat(1024 * 1024 + 64));
      return;
    }
    res.writeHead(200, { 'content-type': 'application/json' });
    // Return a different loopback port (9222) so loopback host/port rewriting is exercised.
    res.end(
      JSON.stringify({
        Browser: 'Chrome/136.0',
        webSocketDebuggerUrl: 'ws://localhost:9222/devtools/browser/test-id-123',
      })
    );
  });
  const { port } = await listenHttpServer(server);
  try {
    const discovered = await discoverCdpWebSocketUrl(
      `http://127.0.0.1:${port}`,
      { 'X-Custom-Auth': 'Bearer demo-123' },
      Date.now() + 5_000
    );
    assert.equal(seenPath, '/json/version');
    assert.equal(seenHeaders['x-custom-auth'], 'Bearer demo-123');
    assert.equal(discovered, `ws://127.0.0.1:${port}/devtools/browser/test-id-123`);

    // Timeout enforcement.
    await assert.rejects(
      () => discoverCdpWebSocketUrl(`http://127.0.0.1:${port}/slow`, {}, Date.now() + 80),
      (err) => err instanceof TimeoutError
    );

    // 1 MiB response cap.
    await assert.rejects(
      () => discoverCdpWebSocketUrl(`http://127.0.0.1:${port}/huge`, {}, Date.now() + 5_000),
      /exceeds 1048576 bytes/
    );

    // connectOverCDP rejects exposeNetwork/bogus options before any network call.
    await assert.rejects(
      () => chromium.connectOverCDP(`http://127.0.0.1:${port}`, { bogus: true }),
      /unsupported option "bogus" in browserType\.connectOverCDP\(\)/
    );
    await assert.rejects(
      () => chromium.connectOverCDP({ wsEndpoint: `http://127.0.0.1:${port}`, bogus: true }),
      /unsupported option "bogus" in browserType\.connectOverCDP\(\)/
    );
  } finally {
    await closeHttpServer(server);
  }
});

test('registerDaemonEndpoint isolation from process.env.PLAYRIGHT_REMOTE + onDisconnect lifecycle', async () => {
  const udsServer = await startMockDaemonServer({ kind: 'uds' });
  const tcpServer = await startMockDaemonServer({ kind: 'tcp', token: 'isolated-tcp-token' });

  const prevRemote = process.env.PLAYRIGHT_REMOTE;
  const prevRemoteToken = process.env.PLAYRIGHT_REMOTE_TOKEN;
  // Poison global PLAYRIGHT_REMOTE to an unreachable address + bad token.
  process.env.PLAYRIGHT_REMOTE = 'tcp://127.0.0.1:1';
  process.env.PLAYRIGHT_REMOTE_TOKEN = 'poisoned-global-token';

  const udsKey = registerDaemonEndpoint({ kind: 'uds', path: udsServer.sockPath });
  const tcpKey = registerDaemonEndpoint({
    kind: 'tcp',
    host: tcpServer.host,
    port: tcpServer.port,
    token: 'isolated-tcp-token',
    displayUrl: `ws://${tcpServer.host}:${tcpServer.port}`,
  });

  try {
    // 1. Registered UDS endpoint completely ignores PLAYRIGHT_REMOTE.
    const udsClient = new DaemonSocketClient(udsKey);
    const udsResp = await udsClient.send('default', 'status');
    assert.equal(udsResp.status, 'ok');
    udsClient.close();

    // 2. Registered TCP endpoint uses its own host/port/token, ignoring PLAYRIGHT_REMOTE.
    let disconnects = 0;
    const tcpClient = new DaemonSocketClient(tcpKey, {
      onDisconnect: () => {
        disconnects++;
      },
    });
    const tcpResp = await tcpClient.send('default', 'status');
    assert.equal(tcpResp.status, 'ok');

    // Unexpected server drop triggers onDisconnect once.
    tcpServer.dropAllClients();
    await new Promise((r) => setTimeout(r, 40));
    assert.equal(disconnects, 1);
    tcpClient.close();
    assert.equal(disconnects, 1);

    // Explicit client.close() does NOT fire onDisconnect.
    let explicitCloseDisconnects = 0;
    const tcpClient2 = new DaemonSocketClient(tcpKey, {
      onDisconnect: () => {
        explicitCloseDisconnects++;
      },
    });
    await tcpClient2.send('default', 'status');
    tcpClient2.close();
    await new Promise((r) => setTimeout(r, 30));
    assert.equal(explicitCloseDisconnects, 0);

    // 3. After unregistering, connecting rejects cleanly without touching PLAYRIGHT_REMOTE.
    unregisterDaemonEndpoint(udsKey);
    const deadClient = new DaemonSocketClient(udsKey);
    await assert.rejects(() => deadClient.send('default', 'status'), /no longer registered/);
    deadClient.close();
  } finally {
    unregisterDaemonEndpoint(udsKey);
    unregisterDaemonEndpoint(tcpKey);
    if (prevRemote === undefined) delete process.env.PLAYRIGHT_REMOTE;
    else process.env.PLAYRIGHT_REMOTE = prevRemote;
    if (prevRemoteToken === undefined) delete process.env.PLAYRIGHT_REMOTE_TOKEN;
    else process.env.PLAYRIGHT_REMOTE_TOKEN = prevRemoteToken;
    await udsServer.close();
    await tcpServer.close();
  }
});

test('chromium.connect(): string/object overloads, server_engine mismatch, no-shutdown on close, disconnect event, and token redaction on auth failure', async () => {
  const secretToken = 'secret-server-token-abcdef123456';
  const tcpServer = await startMockDaemonServer({
    kind: 'tcp',
    token: secretToken,
    serverEngine: 'chromium',
  });
  const wsEndpoint = `ws://${tcpServer.host}:${tcpServer.port}/${secretToken}`;

  try {
    // 1. String overload connects, populates version(), and never sends shutdown on close().
    const b1 = await chromium.connect(wsEndpoint);
    assert.equal(b1.isConnected(), true);
    assert.equal(b1.version(), 'MockChromium/136.0');
    let b1Disconnected = 0;
    b1.on('disconnected', () => {
      b1Disconnected++;
    });
    await b1.close();
    assert.equal(b1.isConnected(), false);
    assert.equal(b1Disconnected, 1);
    assert.ok(!tcpServer.receivedCommands.includes('shutdown'));

    // 2. Object overload + header auth fallback works.
    const b2 = await chromium.connect({
      wsEndpoint: `ws://${tcpServer.host}:${tcpServer.port}`,
      headers: { Authorization: `Bearer ${secretToken}` },
      slowMo: 5,
    });
    assert.equal(b2.isConnected(), true);

    // 3. Cross-engine mismatch fails fast.
    await assert.rejects(
      () => webkit.connect(wsEndpoint),
      /engine mismatch: client requested "webkit" but remote server is running "chromium"/
    );

    // 4. Unexpected server drop fires 'disconnected' once and marks isConnected() false.
    let b2Disconnected = 0;
    b2.on('disconnected', () => {
      b2Disconnected++;
    });
    tcpServer.dropAllClients();
    await new Promise((r) => setTimeout(r, 40));
    assert.equal(b2.isConnected(), false);
    assert.equal(b2Disconnected, 1);
    await b2.close();
    assert.equal(b2Disconnected, 1);

    // 5. Wrong token fails auth without leaking the wrong token in the error message.
    const badToken = 'WRONG_SECRET_TOKEN_SHOULD_NOT_APPEAR';
    await assert.rejects(
      () => chromium.connect(`ws://${tcpServer.host}:${tcpServer.port}/${badToken}`),
      (err) => {
        assert.ok(err instanceof Error);
        assert.match(err.message, /authentication failed/i);
        assert.ok(!err.message.includes(badToken), `Error leaked token: ${err.message}`);
        return true;
      }
    );

    // 6. exposeNetwork is rejected via optionGuard.
    await assert.rejects(
      () => chromium.connect(wsEndpoint, { exposeNetwork: '<loopback>' }),
      /unsupported option "exposeNetwork" in browserType\.connect\(\)/
    );
  } finally {
    await tcpServer.close();
  }
});

test('BrowserContextImpl: attachDiscoveredPages avoids spurious page events and 0-page empty context closes cleanly', async () => {
  const fakeClient = new DaemonSocketClient('/nonexistent-unused.sock');
  try {
    const p1 = new PageImpl(fakeClient, '/nonexistent-unused.sock', 'cdp-s1', {});
    p1.setKnownUrl('https://example.test/one');
    const p2 = new PageImpl(fakeClient, '/nonexistent-unused.sock', 'cdp-s2', { isPrimary: false });
    p2.setKnownUrl('https://example.test/two');

    const ctx = new BrowserContextImpl(p1);
    const pageEvents = [];
    ctx.on('page', (p) => pageEvents.push(p));
    ctx.attachDiscoveredPages([p2]);

    assert.equal(pageEvents.length, 0);
    assert.deepEqual(
      ctx.pages().map((p) => p.url()),
      ['https://example.test/one', 'https://example.test/two']
    );
    await ctx.cleanupLocal();
    assert.equal(ctx.isClosed(), true);
    assert.equal(ctx.pages().length, 0);

    // 0-page discovered default CDP context.
    let factoryCalls = 0;
    const emptyCtx = BrowserContextImpl.createEmpty({
      socketPath: '/nonexistent-unused.sock',
      onFirstNewPage: async () => {
        factoryCalls++;
        const created = new PageImpl(fakeClient, '/nonexistent-unused.sock', 'cdp-lazy-1', {});
        created.setKnownUrl('about:blank');
        return created;
      },
    });
    assert.deepEqual(emptyCtx.pages(), []);
    assert.deepEqual(await emptyCtx.cookies(), []);
    const createdPage = await emptyCtx.newPage();
    assert.equal(factoryCalls, 1);
    assert.equal(emptyCtx.pages().length, 1);
    assert.equal(emptyCtx.pages()[0], createdPage);
    await emptyCtx.cleanupLocal();
    assert.equal(emptyCtx.isClosed(), true);

    // Closing a still-empty 0-page context must never throw.
    const emptyCtx2 = BrowserContextImpl.createEmpty({
      socketPath: '/nonexistent-unused.sock',
      onFirstNewPage: async () => {
        throw new Error('should not be called');
      },
    });
    assert.deepEqual(emptyCtx2.pages(), []);
    await emptyCtx2.close();
    assert.equal(emptyCtx2.isClosed(), true);
  } finally {
    fakeClient.close();
  }
});
