import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs/promises';
import http from 'node:http';
import https from 'node:https';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import tls from 'node:tls';
import zlib from 'node:zlib';

import {
  buildRequestContextInit,
  createStandaloneRequestContext,
  shouldBypassProxy,
} from '../src/apiRequest.ts';
import { leaseBrowserContext, makeBrowser } from '../src/browser.ts';
import { BrowserContextImpl } from '../src/browserContext.ts';
import { ElementHandleImpl } from '../src/handles.ts';
import { PlayRightRpcError, TimeoutError } from '../src/ipc.ts';
import { assertSupportedOptions } from '../src/optionGuard.ts';
import { PageImpl } from '../src/page.ts';

async function listenServer(server) {
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', () => resolve());
  });
  const addr = server.address();
  return { host: '127.0.0.1', port: addr.port };
}

async function closeServer(server) {
  server.closeAllConnections?.();
  await new Promise((resolve) => server.close(() => resolve()));
}

async function readReqBody(req) {
  const chunks = [];
  for await (const c of req) chunks.push(Buffer.isBuffer(c) ? c : Buffer.from(c));
  return Buffer.concat(chunks);
}

/**
 * Generates an ephemeral self-signed CA, HTTPS server cert (SAN 127.0.0.1/localhost),
 * and client cert/key PEM + encrypted PFX using the system `openssl` binary.
 */
async function generateMtlsFixtures(dir, passphrase) {
  const caKey = path.join(dir, 'ca.key');
  const caCert = path.join(dir, 'ca.crt');
  const srvKey = path.join(dir, 'server.key');
  const srvCsr = path.join(dir, 'server.csr');
  const srvCert = path.join(dir, 'server.crt');
  const srvExt = path.join(dir, 'server.ext');
  const cliKey = path.join(dir, 'client.key');
  const cliCsr = path.join(dir, 'client.csr');
  const cliCert = path.join(dir, 'client.crt');
  const cliPfx = path.join(dir, 'client.p12');

  const runOpenSsl = (args) =>
    execFileSync('openssl', args, { cwd: dir, stdio: 'pipe' });

  runOpenSsl([
    'req', '-x509', '-newkey', 'rsa:2048', '-nodes',
    '-keyout', caKey, '-out', caCert, '-days', '2',
    '-subj', '/CN=PlayRight Test CA',
  ]);

  await fs.writeFile(
    srvExt,
    'subjectAltName=IP:127.0.0.1,DNS:localhost\nextendedKeyUsage=serverAuth\n',
    'utf8'
  );
  runOpenSsl([
    'req', '-newkey', 'rsa:2048', '-nodes',
    '-keyout', srvKey, '-out', srvCsr,
    '-subj', '/CN=127.0.0.1',
  ]);
  runOpenSsl([
    'x509', '-req', '-in', srvCsr, '-CA', caCert, '-CAkey', caKey,
    '-CAcreateserial', '-out', srvCert, '-days', '2', '-extfile', srvExt,
  ]);

  runOpenSsl([
    'req', '-newkey', 'rsa:2048', '-nodes',
    '-keyout', cliKey, '-out', cliCsr,
    '-subj', '/CN=playright-mtls-client',
  ]);
  runOpenSsl([
    'x509', '-req', '-in', cliCsr, '-CA', caCert, '-CAkey', caKey,
    '-CAcreateserial', '-out', cliCert, '-days', '2',
  ]);
  runOpenSsl([
    'pkcs12', '-export',
    '-keypbe', 'AES-256-CBC', '-certpbe', 'AES-256-CBC', '-macalg', 'sha256',
    '-inkey', cliKey, '-in', cliCert, '-certfile', caCert,
    '-out', cliPfx, '-passout', `pass:${passphrase}`,
  ]);

  return {
    caCertPath: caCert,
    caCertPem: await fs.readFile(caCert),
    srvKeyPem: await fs.readFile(srvKey),
    srvCertPem: await fs.readFile(srvCert),
    cliKeyPath: cliKey,
    cliCertPath: cliCert,
    cliKeyPem: await fs.readFile(cliKey),
    cliCertPem: await fs.readFile(cliCert),
    cliPfxPath: cliPfx,
    cliPfxBuf: await fs.readFile(cliPfx),
  };
}

test('request.newContext: userAgent default, header override precedence, and control-char validation', async () => {
  const server = http.createServer((req, res) => {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ ua: req.headers['user-agent'] ?? null }));
  });
  const { port } = await listenServer(server);
  const baseURL = `http://127.0.0.1:${port}`;
  try {
    const ctx1 = await createStandaloneRequestContext({
      baseURL,
      userAgent: 'PlayRight-Test-Agent/2.0',
    });
    const r1 = await ctx1.get('/ua');
    assert.equal((await r1.json()).ua, 'PlayRight-Test-Agent/2.0');

    // Per-request header overrides context userAgent (case-insensitive).
    const r2 = await ctx1.get('/ua', { headers: { 'User-Agent': 'PerRequest-UA/1.0' } });
    assert.equal((await r2.json()).ua, 'PerRequest-UA/1.0');
    await ctx1.dispose();

    // extraHTTPHeaders overrides userAgent.
    const ctx2 = await createStandaloneRequestContext({
      baseURL,
      userAgent: 'Default-UA',
      extraHTTPHeaders: { 'User-Agent': 'ExtraHeader-UA' },
    });
    const r3 = await ctx2.get('/ua');
    assert.equal((await r3.json()).ua, 'ExtraHeader-UA');
    await ctx2.dispose();

    await assert.rejects(
      () => createStandaloneRequestContext({ userAgent: 'Bad\r\nAgent' }),
      /CR, LF, or NUL/
    );
    await assert.rejects(
      () => createStandaloneRequestContext({ userAgent: 'Bad\0Agent' }),
      /CR, LF, or NUL/
    );
  } finally {
    await closeServer(server);
  }
});

test('request.newContext: maxRedirects context default, per-request override, and validation', async () => {
  const server = http.createServer((req, res) => {
    if (req.url === '/hop1') {
      res.writeHead(302, { location: '/hop2' });
      res.end('redirect 1');
    } else if (req.url === '/hop2') {
      res.writeHead(302, { location: '/final' });
      res.end('redirect 2');
    } else {
      res.writeHead(200, { 'content-type': 'text/plain' });
      res.end('arrived');
    }
  });
  const { port } = await listenServer(server);
  const baseURL = `http://127.0.0.1:${port}`;
  try {
    const ctxZero = await createStandaloneRequestContext({ baseURL, maxRedirects: 0 });
    const r0 = await ctxZero.get('/hop1');
    assert.equal(r0.status(), 302);
    assert.equal(r0.headers()['location'], '/hop2');

    // Per-request override follows both hops.
    const rOverride = await ctxZero.get('/hop1', { maxRedirects: 2 });
    assert.equal(rOverride.status(), 200);
    assert.equal(await rOverride.text(), 'arrived');
    await ctxZero.dispose();

    const ctxOne = await createStandaloneRequestContext({ baseURL, maxRedirects: 1 });
    const rSingle = await ctxOne.get('/hop2');
    assert.equal(rSingle.status(), 200);
    await assert.rejects(
      () => ctxOne.get('/hop1'),
      /Max redirect count of 1 exceeded/
    );
    await ctxOne.dispose();

    await assert.rejects(
      () => createStandaloneRequestContext({ maxRedirects: -1 }),
      /non-negative integer/
    );
    await assert.rejects(
      () => createStandaloneRequestContext({ maxRedirects: 1.5 }),
      /non-negative integer/
    );
  } finally {
    await closeServer(server);
  }
});

test('request.newContext: failOnStatusCode context default, 3xx allowance, and per-request override', async () => {
  const server = http.createServer((req, res) => {
    if (req.url === '/ok') {
      res.writeHead(200);
      res.end('ok');
    } else if (req.url === '/redir') {
      res.writeHead(302, { location: '/ok' });
      res.end('redirect');
    } else if (req.url === '/not-found') {
      res.writeHead(404, 'Not Found');
      res.end('missing item');
    } else {
      res.writeHead(500, 'Internal Server Error');
      res.end('boom');
    }
  });
  const { port } = await listenServer(server);
  const baseURL = `http://127.0.0.1:${port}`;
  try {
    const ctxFail = await createStandaloneRequestContext({ baseURL, failOnStatusCode: true });
    assert.equal((await ctxFail.get('/ok')).status(), 200);
    // 3xx must NOT throw even when failOnStatusCode is true (Playwright parity).
    const r302 = await ctxFail.get('/redir', { maxRedirects: 0 });
    assert.equal(r302.status(), 302);

    await assert.rejects(
      () => ctxFail.get('/not-found'),
      /404[\s\S]*missing item/
    );
    await assert.rejects(
      () => ctxFail.get('/err'),
      /500[\s\S]*boom/
    );

    // Per-request failOnStatusCode: false overrides context true.
    const r404 = await ctxFail.get('/not-found', { failOnStatusCode: false });
    assert.equal(r404.status(), 404);
    await ctxFail.dispose();

    // Default failOnStatusCode is false; per-request true throws.
    const ctxDefault = await createStandaloneRequestContext({ baseURL });
    assert.equal((await ctxDefault.get('/err')).status(), 500);
    await assert.rejects(
      () => ctxDefault.get('/err', { failOnStatusCode: true }),
      /500/
    );
    await ctxDefault.dispose();
  } finally {
    await closeServer(server);
  }
});

test('request.newContext: httpCredentials Basic/Digest reactive 401, POST replay, proactive send, and origin isolation', async () => {
  const hits = [];
  const serverBAuth = [];

  const serverB = http.createServer((req, res) => {
    serverBAuth.push(req.headers['authorization'] ?? null);
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ server: 'B', auth: req.headers['authorization'] ?? null }));
  });
  const { port: portB } = await listenServer(serverB);
  const originB = `http://127.0.0.1:${portB}`;

  const expectedBasic = `Basic ${Buffer.from('alice:s3cr3t').toString('base64')}`;
  const digestNonce = 'abcdef0123456789';
  const digestOpaque = 'op-999';
  const digestRealm = 'playright-realm';

  function verifyDigest(authHeader, method, uri, algName) {
    if (!authHeader || !authHeader.startsWith('Digest ')) return false;
    const fields = {};
    for (const m of authHeader.slice(7).matchAll(/(\w+)=(?:"([^"]*)"|([^,\s]+))/g)) {
      fields[m[1].toLowerCase()] = m[2] ?? m[3];
    }
    const hashAlg = algName === 'SHA-256' ? 'sha256' : 'md5';
    const H = (s) => crypto.createHash(hashAlg).update(s).digest('hex');
    const ha1 = H(`alice:${digestRealm}:s3cr3t`);
    const ha2 = H(`${method}:${uri}`);
    const expected = H(`${ha1}:${digestNonce}:${fields.nc}:${fields.cnonce}:auth:${ha2}`);
    return (
      fields.username === 'alice' &&
      fields.realm === digestRealm &&
      fields.nonce === digestNonce &&
      fields.opaque === digestOpaque &&
      fields.qop === 'auth' &&
      fields.response === expected
    );
  }

  const serverA = http.createServer(async (req, res) => {
    const body = await readReqBody(req);
    hits.push({ url: req.url, method: req.method, auth: req.headers['authorization'] ?? null, body: body.toString('utf8') });

    if (req.url === '/basic' || req.url === '/basic-post') {
      if (req.headers['authorization'] === expectedBasic) {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ ok: true, body: body.toString('utf8') }));
      } else {
        res.writeHead(401, { 'www-authenticate': 'Basic realm="test"' });
        res.end('unauthorized');
      }
      return;
    }
    if (req.url === '/digest-md5' || req.url === '/digest-sha256') {
      const alg = req.url === '/digest-sha256' ? 'SHA-256' : 'MD5';
      if (verifyDigest(req.headers['authorization'], req.method, req.url, alg)) {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ ok: true, alg, body: body.toString('utf8') }));
      } else {
        res.writeHead(401, {
          'www-authenticate': `Digest realm="${digestRealm}", qop="auth", nonce="${digestNonce}", opaque="${digestOpaque}", algorithm=${alg}`,
        });
        res.end('digest required');
      }
      return;
    }
    if (req.url === '/redirect-to-b') {
      res.writeHead(302, { location: `${originB}/landed` });
      res.end('go to B');
      return;
    }
    res.writeHead(200);
    res.end('ok');
  });
  const { port: portA } = await listenServer(serverA);
  const originA = `http://127.0.0.1:${portA}`;

  try {
    // 1. Reactive Basic (default send: 'unauthorized') + POST body replay.
    hits.length = 0;
    const ctxReactive = await createStandaloneRequestContext({
      baseURL: originA,
      httpCredentials: { username: 'alice', password: 's3cr3t' },
    });
    const rBasic = await ctxReactive.post('/basic-post', { data: { hello: 'world' } });
    assert.equal(rBasic.status(), 200);
    assert.deepEqual(JSON.parse((await rBasic.json()).body), { hello: 'world' });
    assert.equal(hits.length, 2);
    assert.equal(hits[0].auth, null);
    assert.equal(hits[1].auth, expectedBasic);

    // 2. Reactive Digest (MD5 and SHA-256) with POST multipart FormData replay.
    const fd = new FormData();
    fd.append('field', 'digest-value');
    const rDigestMd5 = await ctxReactive.post('/digest-md5', { multipart: fd });
    assert.equal(rDigestMd5.status(), 200);
    const md5Payload = await rDigestMd5.json();
    assert.equal(md5Payload.alg, 'MD5');
    assert.match(md5Payload.body, /digest-value/);

    const rDigestSha = await ctxReactive.get('/digest-sha256');
    assert.equal(rDigestSha.status(), 200);
    assert.equal((await rDigestSha.json()).alg, 'SHA-256');
    await ctxReactive.dispose();

    // 3. Wrong password returns 401 after at most 1 retry (2 total hits, no infinite loop).
    hits.length = 0;
    const ctxWrong = await createStandaloneRequestContext({
      baseURL: originA,
      httpCredentials: { username: 'alice', password: 'wrong' },
    });
    const rWrong = await ctxWrong.get('/basic');
    assert.equal(rWrong.status(), 401);
    assert.equal(hits.length, 2);
    await ctxWrong.dispose();

    // 4. send: 'always' sends Authorization proactively in 1 hit AND origin scoping prevents cross-origin leak.
    hits.length = 0;
    serverBAuth.length = 0;
    const ctxScoped = await createStandaloneRequestContext({
      baseURL: originA,
      httpCredentials: {
        username: 'alice',
        password: 's3cr3t',
        origin: originA,
        send: 'always',
      },
    });
    const rAlways = await ctxScoped.get('/basic');
    assert.equal(rAlways.status(), 200);
    assert.equal(hits.length, 1);
    assert.equal(hits[0].auth, expectedBasic);

    // Direct call to non-matching originB must NOT receive credentials.
    const rDirectB = await ctxScoped.get(`${originB}/check`);
    assert.equal(rDirectB.status(), 200);
    assert.equal((await rDirectB.json()).auth, null);

    // Cross-origin redirect from matching originA to non-matching originB must NOT leak credentials.
    const rRedirB = await ctxScoped.get('/redirect-to-b');
    assert.equal(rRedirB.status(), 200);
    assert.equal((await rRedirB.json()).auth, null);
    assert.deepEqual(serverBAuth, [null, null]);
    await ctxScoped.dispose();

    // 5. Validation rejects malformed httpCredentials.
    await assert.rejects(
      () => createStandaloneRequestContext({ httpCredentials: { username: 'a\nb', password: 'x' } }),
      /CR, LF, or NUL/
    );
    await assert.rejects(
      () => createStandaloneRequestContext({ httpCredentials: { username: 'a', password: 'x', send: 'never' } }),
      /unauthorized.*always/
    );
    await assert.rejects(
      () => createStandaloneRequestContext({ httpCredentials: { username: 'a', password: 'x', origin: 'ftp://example.com' } }),
      /http: or https:/
    );
  } finally {
    await closeServer(serverA);
    await closeServer(serverB);
  }
});

test('request.newContext: proxy bypass rules, HTTP forward proxy, HTTPS CONNECT + 407, SOCKS5, and validation', async () => {
  // Unit checks for shouldBypassProxy
  assert.equal(shouldBypassProxy(new URL('http://127.0.0.1:8080/a'), undefined), false);
  assert.equal(shouldBypassProxy(new URL('http://127.0.0.1:8080/a'), '<-loopback>'), false);
  assert.equal(shouldBypassProxy(new URL('http://127.0.0.1:8080/a'), '*'), true);
  assert.equal(shouldBypassProxy(new URL('http://localhost:3000/a'), '<local>'), true);
  assert.equal(shouldBypassProxy(new URL('http://intranet/a'), '<local>'), true);
  assert.equal(shouldBypassProxy(new URL('https://api.example.com/a'), '.example.com'), true);
  assert.equal(shouldBypassProxy(new URL('https://example.com/a'), '.example.com'), true);
  assert.equal(shouldBypassProxy(new URL('https://notexample.com/a'), '.example.com'), false);
  assert.equal(shouldBypassProxy(new URL('https://sub.example.com/a'), '*.example.com'), true);
  assert.equal(shouldBypassProxy(new URL('https://example.com/a'), '*.example.com'), false);
  assert.equal(shouldBypassProxy(new URL('http://[::1]:8080/a'), '[::1]:8080'), true);
  assert.equal(shouldBypassProxy(new URL('http://[::1]:9090/a'), '[::1]:8080'), false);
  assert.equal(shouldBypassProxy(new URL('http://example.com:8080/a'), 'http://example.com:8080'), true);
  assert.equal(shouldBypassProxy(new URL('https://example.com:8080/a'), 'http://example.com:8080'), false);

  const tmpDir = await fs.mkdtemp(path.join(os.tmpdir(), 'pr-wave2-proxy-'));
  const certs = await generateMtlsFixtures(tmpDir, 'pw123');

  // Origin HTTP server (records received headers, can redirect to originBypass).
  const originHeadersSeen = [];
  const originBypass = http.createServer((req, res) => {
    originHeadersSeen.push({ where: 'bypass-origin', proxyAuth: req.headers['proxy-authorization'] ?? null });
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ direct: true, proxyAuth: req.headers['proxy-authorization'] ?? null }));
  });
  const { port: bypassPort } = await listenServer(originBypass);

  const originHttp = http.createServer((req, res) => {
    originHeadersSeen.push({ where: 'http-origin', proxyAuth: req.headers['proxy-authorization'] ?? null });
    if (req.url === '/redir-bypass') {
      res.writeHead(302, { location: `http://127.0.0.1:${bypassPort}/after` });
      res.end();
      return;
    }
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ origin: 'http', path: req.url, proxyAuth: req.headers['proxy-authorization'] ?? null }));
  });
  const { port: originHttpPort } = await listenServer(originHttp);

  // Origin HTTPS server (gzip response + records headers).
  const originHttps = https.createServer(
    { key: certs.srvKeyPem, cert: certs.srvCertPem },
    (req, res) => {
      originHeadersSeen.push({ where: 'https-origin', proxyAuth: req.headers['proxy-authorization'] ?? null });
      const payload = Buffer.from(
        JSON.stringify({
          origin: 'https',
          path: req.url,
          proxyAuth: req.headers['proxy-authorization'] ?? null,
        })
      );
      const gz = zlib.gzipSync(payload);
      res.writeHead(200, {
        'content-type': 'application/json',
        'content-encoding': 'gzip',
      });
      res.end(gz);
    }
  );
  const { port: originHttpsPort } = await listenServer(originHttps);

  // Local HTTP forward + CONNECT tunnel proxy requiring Basic proxy auth (`pxuser:pxpass`).
  const expectedProxyAuth = `Basic ${Buffer.from('pxuser:pxpass').toString('base64')}`;
  const proxyEvents = [];
  const proxyServer = http.createServer((req, res) => {
    proxyEvents.push({ type: 'http', url: req.url, auth: req.headers['proxy-authorization'] ?? null });
    if (req.headers['proxy-authorization'] !== expectedProxyAuth) {
      res.writeHead(407, 'Proxy Authentication Required', {
        'proxy-authenticate': 'Basic realm="proxy"',
      });
      res.end('proxy auth required');
      return;
    }
    const target = new URL(req.url);
    const fwdHeaders = { ...req.headers };
    delete fwdHeaders['proxy-authorization'];
    const fwd = http.request(
      {
        host: target.hostname,
        port: Number(target.port) || 80,
        path: `${target.pathname}${target.search}`,
        method: req.method,
        headers: fwdHeaders,
      },
      (upRes) => {
        res.writeHead(upRes.statusCode ?? 502, upRes.headers);
        upRes.pipe(res);
      }
    );
    fwd.on('error', (err) => {
      res.writeHead(502);
      res.end(err.message);
    });
    req.pipe(fwd);
  });
  const proxyConnectSockets = new Set();
  proxyServer.on('connect', (req, clientSocket, head) => {
    proxyConnectSockets.add(clientSocket);
    clientSocket.once('close', () => proxyConnectSockets.delete(clientSocket));
    proxyEvents.push({ type: 'connect', url: req.url, auth: req.headers['proxy-authorization'] ?? null });
    if (req.headers['proxy-authorization'] !== expectedProxyAuth) {
      clientSocket.write('HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm="proxy"\r\n\r\n');
      clientSocket.end();
      return;
    }
    const [host, portStr] = req.url.split(':');
    const upstream = net.connect(Number(portStr), host, () => {
      proxyConnectSockets.add(upstream);
      upstream.once('close', () => proxyConnectSockets.delete(upstream));
      clientSocket.write('HTTP/1.1 200 Connection Established\r\n\r\n');
      if (head && head.length > 0) upstream.write(head);
      upstream.pipe(clientSocket);
      clientSocket.pipe(upstream);
    });
    upstream.on('error', () => clientSocket.destroy());
    clientSocket.on('error', () => upstream.destroy());
  });
  const { port: proxyPort } = await listenServer(proxyServer);

  // Local SOCKS5 stub proxy (RFC 1928 + RFC 1929, checks ATYP === 0x03).
  const socksEvents = [];
  const socksSockets = new Set();
  const socksServer = net.createServer((client) => {
    socksSockets.add(client);
    client.once('close', () => socksSockets.delete(client));
    let stage = 'greeting';
    let acc = Buffer.alloc(0);
    const handle = () => {
      if (stage === 'greeting') {
        if (acc.length < 2) return;
        const nMethods = acc[1];
        if (acc.length < 2 + nMethods) return;
        const methods = [...acc.subarray(2, 2 + nMethods)];
        acc = acc.subarray(2 + nMethods);
        if (methods.includes(0x02)) {
          stage = 'auth';
          client.write(Buffer.from([0x05, 0x02]));
          handle();
        } else {
          client.end(Buffer.from([0x05, 0xff]));
        }
        return;
      }
      if (stage === 'auth') {
        if (acc.length < 2) return;
        const uLen = acc[1];
        if (acc.length < 2 + uLen + 1) return;
        const u = acc.subarray(2, 2 + uLen).toString('utf8');
        const pLen = acc[2 + uLen];
        if (acc.length < 3 + uLen + pLen) return;
        const p = acc.subarray(3 + uLen, 3 + uLen + pLen).toString('utf8');
        acc = acc.subarray(3 + uLen + pLen);
        if (u === 's5user' && p === 's5pass') {
          stage = 'request';
          client.write(Buffer.from([0x01, 0x00]));
          handle();
        } else {
          client.end(Buffer.from([0x01, 0x01]));
        }
        return;
      }
      if (stage === 'request') {
        if (acc.length < 5) return;
        const atyp = acc[3];
        if (atyp !== 0x03) {
          client.end(Buffer.from([0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0]));
          return;
        }
        const hostLen = acc[4];
        if (acc.length < 5 + hostLen + 2) return;
        const dstHost = acc.subarray(5, 5 + hostLen).toString('utf8');
        const dstPort = acc.readUInt16BE(5 + hostLen);
        const leftover = acc.subarray(5 + hostLen + 2);
        socksEvents.push({ atyp, dstHost, dstPort });
        stage = 'piped';
        client.removeListener('data', onData);
        const upstream = net.connect(dstPort, dstHost, () => {
          client.write(Buffer.from([0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0]));
          if (leftover.length > 0) upstream.write(leftover);
          client.pipe(upstream);
          upstream.pipe(client);
        });
        upstream.on('error', () => client.destroy());
        client.on('error', () => upstream.destroy());
      }
    };
    const onData = (chunk) => {
      acc = Buffer.concat([acc, chunk]);
      handle();
    };
    client.on('data', onData);
  });
  const { port: socksPort } = await listenServer(socksServer);

  // Stalled proxy to verify timeout destroys socket cleanly.
  const stalledSockets = [];
  const stalledProxy = net.createServer((s) => {
    stalledSockets.push(s);
  });
  const { port: stalledPort } = await listenServer(stalledProxy);

  try {
    // 1. HTTP forward proxy with auth + bypass + redirect to bypassed host.
    const ctxProxy = await createStandaloneRequestContext({
      ignoreHTTPSErrors: true,
      proxy: {
        server: `127.0.0.1:${proxyPort}`, // bare host:port -> http://
        username: 'pxuser',
        password: 'pxpass',
        bypass: `127.0.0.1:${bypassPort}`,
      },
    });
    const rHttp = await ctxProxy.get(`http://127.0.0.1:${originHttpPort}/hello?x=1#frag`);
    assert.equal(rHttp.status(), 200);
    assert.equal((await rHttp.json()).path, '/hello?x=1');
    assert.equal(proxyEvents[0].type, 'http');
    assert.equal(proxyEvents[0].url, `http://127.0.0.1:${originHttpPort}/hello?x=1`);

    // Bypassed direct request does NOT hit proxy and does NOT leak Proxy-Authorization.
    const beforeCount = proxyEvents.length;
    const rBypass = await ctxProxy.get(`http://127.0.0.1:${bypassPort}/direct`);
    assert.equal(rBypass.status(), 200);
    assert.equal((await rBypass.json()).proxyAuth, null);
    assert.equal(proxyEvents.length, beforeCount);

    // Redirect from proxied origin to bypassed origin must NOT leak Proxy-Authorization.
    const rRedirBypass = await ctxProxy.get(`http://127.0.0.1:${originHttpPort}/redir-bypass`);
    assert.equal(rRedirBypass.status(), 200);
    assert.equal((await rRedirBypass.json()).proxyAuth, null);

    // 2. HTTPS CONNECT tunnel + gzip decompression + NO Proxy-Authorization leaked to origin!
    const rHttps = await ctxProxy.get(`https://127.0.0.1:${originHttpsPort}/secure`);
    assert.equal(rHttps.status(), 200);
    const httpsBody = await rHttps.json();
    assert.equal(httpsBody.origin, 'https');
    assert.equal(httpsBody.path, '/secure');
    assert.equal(httpsBody.proxyAuth, null);
    assert.ok(proxyEvents.some((e) => e.type === 'connect' && e.auth === expectedProxyAuth));
    await ctxProxy.dispose();

    // 3. Wrong proxy creds -> 407 on HTTP and CONNECT error mentioning 407 on HTTPS.
    const ctxBadProxy = await createStandaloneRequestContext({
      ignoreHTTPSErrors: true,
      proxy: {
        server: `http://127.0.0.1:${proxyPort}`,
        username: 'pxuser',
        password: 'wrong',
      },
    });
    const r407 = await ctxBadProxy.get(`http://127.0.0.1:${originHttpPort}/hello`);
    assert.equal(r407.status(), 407);
    await assert.rejects(
      () => ctxBadProxy.get(`https://127.0.0.1:${originHttpsPort}/secure`),
      /407/
    );
    await ctxBadProxy.dispose();

    // 4. SOCKS5 proxy (HTTP + HTTPS) with RFC 1929 auth & ATYP=0x03.
    const ctxSocks = await createStandaloneRequestContext({
      ignoreHTTPSErrors: true,
      proxy: {
        server: `socks5://127.0.0.1:${socksPort}`,
        username: 's5user',
        password: 's5pass',
      },
    });
    const rSocksHttp = await ctxSocks.get(`http://127.0.0.1:${originHttpPort}/via-socks`);
    assert.equal(rSocksHttp.status(), 200);
    assert.equal((await rSocksHttp.json()).path, '/via-socks');

    const rSocksHttps = await ctxSocks.get(`https://127.0.0.1:${originHttpsPort}/via-socks-tls`);
    assert.equal(rSocksHttps.status(), 200);
    assert.equal((await rSocksHttps.json()).path, '/via-socks-tls');
    assert.equal(socksEvents.length, 2);
    assert.equal(socksEvents[0].atyp, 0x03);
    assert.equal(socksEvents[1].atyp, 0x03);
    await ctxSocks.dispose();

    // 5. Timeout against stalled proxy throws TimeoutError cleanly.
    const ctxStall = await createStandaloneRequestContext({
      timeout: 120,
      proxy: { server: `socks5://127.0.0.1:${stalledPort}` },
    });
    await assert.rejects(
      () => ctxStall.get(`http://127.0.0.1:${originHttpPort}/timeout`),
      (err) => err instanceof TimeoutError
    );
    await ctxStall.dispose();

    // 6. Proxy validation rejects malformed configs.
    for (const badServer of [
      '',
      'http://127.0.0.1:8080/path',
      'http://127.0.0.1:8080?q=1',
      'http://user:pass@127.0.0.1:8080',
      'http://127.0.0.1:8080\r\nX-Inject: 1',
      'http://127.0.0.1:0',
      'http://127.0.0.1:99999',
      'ftp://127.0.0.1:21',
      'http://127.0.0.1:8080,evil.com',
    ]) {
      await assert.rejects(
        () => createStandaloneRequestContext({ proxy: { server: badServer } }),
        /proxy\.server/
      );
    }
    await assert.rejects(
      () => createStandaloneRequestContext({ proxy: { server: 'socks5://127.0.0.1:1080', username: 'a'.repeat(256) } }),
      /255/
    );
    await assert.rejects(
      () => createStandaloneRequestContext({ proxy: { server: 'http://127.0.0.1:8080', bypass: 'a'.repeat(4097) } }),
      /4096/
    );
  } finally {
    for (const s of stalledSockets) s.destroy();
    for (const s of socksSockets) s.destroy();
    for (const s of proxyConnectSockets) s.destroy();
    await Promise.all([
      closeServer(originBypass),
      closeServer(originHttp),
      closeServer(originHttps),
      closeServer(proxyServer),
      closeServer(socksServer),
      closeServer(stalledProxy),
    ]);
    await fs.rm(tmpDir, { recursive: true, force: true });
  }
});

test('request.newContext: clientCertificates mTLS (PEM inline, PEM path, PFX + passphrase, origin pinning, validation)', async () => {
  const tmpDir = await fs.mkdtemp(path.join(os.tmpdir(), 'pr-wave2-mtls-'));
  const passphrase = 's3cr3t-p@ss-phrase';
  const certs = await generateMtlsFixtures(tmpDir, passphrase);

  function createMtlsHttpServer(tlsOpts, handler) {
    const sockets = new Set();
    const srv = tls.createServer(tlsOpts, (sock) => {
      sockets.add(sock);
      sock.once('close', () => sockets.delete(sock));
      let raw = '';
      sock.on('data', (chunk) => {
        raw += chunk.toString('latin1');
        const idx = raw.indexOf('\r\n\r\n');
        if (idx < 0) return;
        const firstLine = raw.slice(0, idx).split('\r\n')[0] ?? '';
        const urlPath = firstLine.split(' ')[1] ?? '/';
        const { status, headers = {}, body = '' } = handler(urlPath, sock);
        const bodyBuf = Buffer.from(body, 'utf8');
        let resp = `HTTP/1.1 ${status} OK\r\nContent-Length: ${bodyBuf.length}\r\nConnection: close\r\n`;
        for (const [k, v] of Object.entries(headers)) resp += `${k}: ${v}\r\n`;
        resp += '\r\n';
        sock.end(Buffer.concat([Buffer.from(resp, 'latin1'), bodyBuf]));
      });
      sock.on('error', () => {});
    });
    srv.closeAllConnections = () => {
      for (const s of sockets) s.destroy();
    };
    return srv;
  }

  // Server B: optional client cert, reports whether a client cert was sent.
  const mtlsServerB = createMtlsHttpServer(
    {
      key: certs.srvKeyPem,
      cert: certs.srvCertPem,
      ca: certs.caCertPem,
      requestCert: true,
      rejectUnauthorized: false,
    },
    (_urlPath, sock) => {
      const peer =
        typeof sock.getPeerCertificate === 'function' ? sock.getPeerCertificate() : null;
      const authorized = Boolean(sock.authorized);
      return {
        status: 200,
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({
          authorized,
          hasCert: peer ? Boolean(peer.subject && peer.subject.CN) : authorized,
          cn: peer?.subject?.CN ?? null,
        }),
      };
    }
  );
  const { port: portB } = await listenServer(mtlsServerB);
  const originB = `https://127.0.0.1:${portB}`;

  // Server A: strict mTLS (`requestCert: true, rejectUnauthorized: true`).
  const mtlsServerA = createMtlsHttpServer(
    {
      key: certs.srvKeyPem,
      cert: certs.srvCertPem,
      ca: certs.caCertPem,
      requestCert: true,
      rejectUnauthorized: true,
    },
    (urlPath, sock) => {
      if (urlPath === '/redirect-to-b') {
        return {
          status: 302,
          headers: { location: `${originB}/after` },
          body: '',
        };
      }
      const peer =
        typeof sock.getPeerCertificate === 'function' ? sock.getPeerCertificate() : null;
      return {
        status: 200,
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({
          authorized: Boolean(sock.authorized),
          cn: peer?.subject?.CN ?? null,
        }),
      };
    }
  );
  const { port: portA } = await listenServer(mtlsServerA);
  const originA = `https://127.0.0.1:${portA}`;

  try {
    // Without client certificate, strict mTLS server rejects handshake.
    const ctxNoCert = await createStandaloneRequestContext({ ignoreHTTPSErrors: true });
    await assert.rejects(() => ctxNoCert.get(`${originA}/secret`));
    await ctxNoCert.dispose();

    // 1. PEM inline Buffers.
    const ctxPemInline = await createStandaloneRequestContext({
      ignoreHTTPSErrors: true,
      clientCertificates: [
        { origin: originA, cert: certs.cliCertPem, key: certs.cliKeyPem },
      ],
    });
    const rInline = await ctxPemInline.get(`${originA}/secret`);
    assert.equal(rInline.status(), 200);
    const inlineJson = await rInline.json();
    assert.equal(inlineJson.authorized, true);
    if (inlineJson.cn !== null) assert.equal(inlineJson.cn, 'playright-mtls-client');

    // Non-matching originB must NOT receive the client certificate.
    const rOther = await ctxPemInline.get(`${originB}/check`);
    assert.equal(rOther.status(), 200);
    assert.equal((await rOther.json()).hasCert, false);

    // Cross-origin redirect from originA -> originB must NOT send client cert to originB.
    const rRedir = await ctxPemInline.get(`${originA}/redirect-to-b`);
    assert.equal(rRedir.status(), 200);
    assert.equal((await rRedir.json()).hasCert, false);
    await ctxPemInline.dispose();

    // 2. PEM file paths resolved relative to configDir via buildRequestContextInit.
    const initFromPaths = await buildRequestContextInit(
      {
        ignoreHTTPSErrors: true,
        clientCertificates: [
          { origin: `${originA}/ignored-path`, certPath: 'client.crt', keyPath: 'client.key' },
        ],
      },
      {},
      tmpDir
    );
    const ctxPemPaths = await createStandaloneRequestContext({
      ignoreHTTPSErrors: true,
      clientCertificates: [
        { origin: originA, certPath: certs.cliCertPath, keyPath: certs.cliKeyPath },
      ],
    });
    assert.equal(initFromPaths.clientCertificates?.length, 1);
    assert.equal(initFromPaths.clientCertificates?.[0].origin, originA);
    const rPaths = await ctxPemPaths.get(`${originA}/secret`);
    assert.equal(rPaths.status(), 200);
    const pathsJson = await rPaths.json();
    assert.equal(pathsJson.authorized, true);
    if (pathsJson.cn !== null) assert.equal(pathsJson.cn, 'playright-mtls-client');
    await ctxPemPaths.dispose();

    // 3. PFX inline + passphrase, and PFX path + passphrase.
    const ctxPfxInline = await createStandaloneRequestContext({
      ignoreHTTPSErrors: true,
      clientCertificates: [
        { origin: originA, pfx: certs.cliPfxBuf, passphrase },
      ],
    });
    const rPfx1 = await ctxPfxInline.get(`${originA}/secret`);
    assert.equal(rPfx1.status(), 200);
    const pfx1Json = await rPfx1.json();
    assert.equal(pfx1Json.authorized, true);
    if (pfx1Json.cn !== null) assert.equal(pfx1Json.cn, 'playright-mtls-client');
    await ctxPfxInline.dispose();

    const ctxPfxPath = await createStandaloneRequestContext({
      ignoreHTTPSErrors: true,
      clientCertificates: [
        { origin: originA, pfxPath: certs.cliPfxPath, passphrase },
      ],
    });
    const rPfx2 = await ctxPfxPath.get(`${originA}/secret`);
    assert.equal(rPfx2.status(), 200);
    const pfx2Json = await rPfx2.json();
    assert.equal(pfx2Json.authorized, true);
    if (pfx2Json.cn !== null) assert.equal(pfx2Json.cn, 'playright-mtls-client');
    await ctxPfxPath.dispose();

    // 4. Validation errors (and passphrase never leaked in errors).
    await assert.rejects(
      () =>
        createStandaloneRequestContext({
          clientCertificates: [{ origin: 'http://127.0.0.1:8080', cert: certs.cliCertPem, key: certs.cliKeyPem }],
        }),
      /https:/
    );
    await assert.rejects(
      () =>
        createStandaloneRequestContext({
          clientCertificates: [{ origin: originA, cert: certs.cliCertPem, key: certs.cliKeyPem, pfx: certs.cliPfxBuf }],
        }),
      /both PEM.*PFX/
    );
    await assert.rejects(
      () =>
        createStandaloneRequestContext({
          clientCertificates: [{ origin: originA, cert: certs.cliCertPem, certPath: certs.cliCertPath, key: certs.cliKeyPem }],
        }),
      /both cert and certPath/
    );
    await assert.rejects(
      () =>
        createStandaloneRequestContext({
          clientCertificates: [{ origin: originA, cert: certs.cliCertPem }],
        }),
      /requires key or keyPath/
    );
    await assert.rejects(
      () =>
        createStandaloneRequestContext({
          clientCertificates: [{ origin: originA, pfxPath: path.join(tmpDir, 'nonexistent.p12'), passphrase }],
        }),
      (err) => {
        assert.match(err.message, /failed to read/);
        assert.equal(err.message.includes(passphrase), false);
        return true;
      }
    );
  } finally {
    await Promise.all([closeServer(mtlsServerA), closeServer(mtlsServerB)]);
    await fs.rm(tmpDir, { recursive: true, force: true });
  }
});

test('page.waitForURL waitUntil validation, staged wait_for_load_state, redirect re-check, and waitForNavigation delegation', async () => {
  assert.doesNotThrow(() =>
    assertSupportedOptions('page.waitForURL', { timeout: 1000, waitUntil: 'networkidle' })
  );

  const calls = [];
  let urlQueue = ['http://app.test/target'];
  const fakeClient = {
    send: async (_sid, method, params) => {
      calls.push({ method, params });
      if (method === 'locator_query' && params?.query?.query === 'page_url') {
        const next = urlQueue.length > 1 ? urlQueue.shift() : urlQueue[0];
        return { data: { payload: next } };
      }
      if (method === 'wait_for_load_state') {
        return { data: { payload: true } };
      }
      return { data: {} };
    },
    setSessionSlowMo() {},
    setSessionHook() {},
    close() {},
  };

  const page = new PageImpl(fakeClient, '', 'sess-1', {});

  // 1. Invalid waitUntil rejected.
  await assert.rejects(
    () => page.waitForURL('**/target', { waitUntil: 'bogus' }),
    /expected waitUntil to be one of/
  );

  // 2. waitUntil: 'commit' returns immediately without wait_for_load_state.
  calls.length = 0;
  urlQueue = ['http://app.test/target'];
  await page.waitForURL('**/target', { waitUntil: 'commit', timeout: 1000 });
  assert.equal(calls.some((c) => c.method === 'wait_for_load_state'), false);

  // 3. waitUntil: 'domcontentloaded' waits for load state and re-verifies URL.
  calls.length = 0;
  urlQueue = ['http://app.test/target', 'http://app.test/target'];
  await page.waitForURL('**/target', { waitUntil: 'domcontentloaded', timeout: 1000 });
  const loadCalls = calls.filter((c) => c.method === 'wait_for_load_state');
  assert.equal(loadCalls.length, 1);
  assert.equal(loadCalls[0].params.state, 'domcontentloaded');

  // 4. Intermediate redirect moving away before load completes keeps polling until final match.
  calls.length = 0;
  urlQueue = [
    'http://app.test/target',   // first match
    'http://app.test/inter',    // re-verify after waitForLoadState sees redirect away
    'http://app.test/target',   // next poll matches again
    'http://app.test/target',   // re-verify succeeds
  ];
  await page.waitForURL('**/target', { waitUntil: 'load', timeout: 2000 });
  assert.equal(calls.filter((c) => c.method === 'wait_for_load_state').length, 2);

  // 5. waitForNavigation({ url, waitUntil: 'commit' }) delegates to waitForURL without extra load wait.
  calls.length = 0;
  urlQueue = ['http://app.test/nav'];
  await page.waitForNavigation({ url: '**/nav', waitUntil: 'commit', timeout: 1000 });
  assert.equal(calls.some((c) => c.method === 'wait_for_load_state'), false);
});

test('browser.newContext and leaseBrowserContext: clientCertificates fail-closed, bypassCSP/serviceWorkers wire fields, strictSelectors propagation', async () => {
  const sent = [];
  const fakeClient = {
    send: async (_sid, method, params) => {
      sent.push({ method, params });
      if (method === 'lease_test_context') {
        return {
          data: {
            payload: {
              session_id: 'leased-1',
              viewport: { width: 1280, height: 720 },
            },
          },
        };
      }
      return { data: {} };
    },
    setSessionSlowMo() {},
    setSessionHook() {},
    close() {},
  };

  const browser = makeBrowser({
    client: fakeClient,
    socketPath: '',
    engine: 'chromium',
    configDir: process.cwd(),
    baseUse: () => ({}),
    mainContext: () => null,
    extraContexts: [],
  });

  // 1. Non-empty clientCertificates rejected fail-closed with UnsupportedByEngine without hitting daemon.
  await assert.rejects(
    () =>
      browser.newContext({
        clientCertificates: [{ origin: 'https://example.com', cert: Buffer.from('a'), key: Buffer.from('b') }],
      }),
    (err) => err instanceof PlayRightRpcError && err.code === 'UnsupportedByEngine'
  );
  assert.equal(sent.length, 0);

  // 2. Empty clientCertificates: [] passes cleanly and sends bypass_csp / service_workers.
  const ctx = await browser.newContext({
    clientCertificates: [],
    bypassCSP: true,
    serviceWorkers: 'block',
    strictSelectors: true,
  });
  assert.equal(sent.length, 1);
  assert.equal(sent[0].method, 'lease_test_context');
  assert.equal(sent[0].params.bypass_csp, true);
  assert.equal(sent[0].params.service_workers, 'block');
  assert.equal('strictSelectors' in sent[0].params, false);
  await ctx.close();

  // 3. leaseBrowserContext directly rejects non-empty use.clientCertificates.
  await assert.rejects(
    () =>
      leaseBrowserContext(
        fakeClient,
        '',
        'chromium',
        { clientCertificates: [{ origin: 'https://example.com', cert: Buffer.from('a'), key: Buffer.from('b') }] },
        process.cwd()
      ),
    (err) => err instanceof PlayRightRpcError && err.code === 'UnsupportedByEngine'
  );
});

test('strictSelectors: Page, Frame, ElementHandle, dragAndDrop, waitForSelector, and child page inheritance', async () => {
  const sent = [];
  const fakeClient = {
    send: async (_sid, method, params) => {
      sent.push({ method, params });
      if (method === 'query_handles') {
        return {
          data: {
            payload: [
              { handle_id: 'h1', is_element: true, js_type: 'object', preview: 'div.dup' },
              { handle_id: 'h2', is_element: true, js_type: 'object', preview: 'div.dup' },
            ],
          },
        };
      }
      if (method === 'query_handle') {
        return {
          data: {
            payload: { handle_id: 'h1', is_element: true, js_type: 'object', preview: 'div.dup' },
          },
        };
      }
      if (method === 'call_on_handle') {
        return { data: { payload: { value: true } } };
      }
      if (method === 'locator_query') {
        return { data: { payload: 'http://app.test/' } };
      }
      return { data: {} };
    },
    setSessionSlowMo() {},
    setSessionHook() {},
    close() {},
  };

  const strictPage = new PageImpl(fakeClient, '', 'sess-strict', { strictSelectors: true });
  const ctx = new BrowserContextImpl(strictPage);
  assert.equal(strictPage.isStrictSelectors(), true);

  // 1. page.$ throws strict mode violation & disposes both handles; explicit strict: false succeeds.
  sent.length = 0;
  await assert.rejects(
    () => strictPage.$('.dup'),
    /strict mode violation: "\.dup" resolved to 2 elements/
  );
  const released = sent.filter((c) => c.method === 'release_handle').map((c) => c.params.handle_id);
  assert.deepEqual(released.sort(), ['h1', 'h2']);

  const nonStrictHandle = await strictPage.$('.dup', { strict: false });
  assert.ok(nonStrictHandle);
  await nonStrictHandle.dispose();

  // 2. page.$eval throws strict mode violation.
  await assert.rejects(
    () => strictPage.$eval('.dup', (el) => el.textContent),
    /strict mode violation: "\.dup" resolved to 2 elements/
  );

  // 3. page.waitForSelector throws immediately (no retry until timeout) when strict; strict: false succeeds.
  const t0 = Date.now();
  await assert.rejects(
    () => strictPage.waitForSelector('.dup', { timeout: 5000 }),
    /strict mode violation: "\.dup" resolved to 2 elements/
  );
  assert.ok(Date.now() - t0 < 1000, 'waitForSelector should throw strict violation immediately');

  const found = await strictPage.waitForSelector('.dup', { strict: false, timeout: 1000 });
  assert.ok(found);
  await found.dispose();

  // 4. Shorthand actions (click, dragAndDrop) omit nth(0) when strictSelectors: true and include nth(0) when overridden.
  sent.length = 0;
  await strictPage.click('.dup');
  const strictClickCall = sent.find((c) => c.method === 'locator_action' && c.params?.action?.action === 'click');
  assert.ok(strictClickCall);
  assert.equal(
    strictClickCall.params.locator.steps.some((s) => s.kind === 'nth'),
    false
  );

  sent.length = 0;
  await strictPage.click('.dup', { strict: false });
  const relaxedClickCall = sent.find((c) => c.method === 'locator_action' && c.params?.action?.action === 'click');
  assert.ok(relaxedClickCall);
  assert.equal(
    relaxedClickCall.params.locator.steps.some((s) => s.kind === 'nth' && s.index === 0),
    true
  );

  sent.length = 0;
  await strictPage.dragAndDrop('.src', '.dst');
  const strictDrag = sent.find((c) => c.method === 'locator_action' && c.params?.action?.action === 'drag_to');
  assert.ok(strictDrag);
  assert.equal(strictDrag.params.locator.steps.some((s) => s.kind === 'nth'), false);
  assert.equal(strictDrag.params.action.target.steps.some((s) => s.kind === 'nth'), false);

  sent.length = 0;
  await strictPage.dragAndDrop('.src', '.dst', { strict: false });
  const relaxedDrag = sent.find((c) => c.method === 'locator_action' && c.params?.action?.action === 'drag_to');
  assert.ok(relaxedDrag);
  assert.equal(relaxedDrag.params.locator.steps.some((s) => s.kind === 'nth' && s.index === 0), true);
  assert.equal(relaxedDrag.params.action.target.steps.some((s) => s.kind === 'nth' && s.index === 0), true);

  // 5. Frame & ElementHandle honor strictSelectors.
  const mainFrame = strictPage.mainFrame();
  assert.equal(mainFrame.isStrictSelectors(), true);
  await assert.rejects(
    () => mainFrame.$('.dup'),
    /strict mode violation: "\.dup" resolved to 2 elements/
  );
  const frameRelaxed = await mainFrame.$('.dup', { strict: false });
  assert.ok(frameRelaxed);
  await frameRelaxed.dispose();

  const elHandle = new ElementHandleImpl({
    host: {
      client: fakeClient,
      sessionId: 'sess-strict',
      page: () => strictPage,
      defaultTimeout: () => 5000,
      strictSelectors: () => true,
      waitDialogReady: async () => {},
      syncUrlBestEffort: async () => {},
      resolveFrameById: () => mainFrame,
      resolveContentFrame: async () => null,
    },
    handleId: 'parent-1',
    preview: 'div#parent',
  });
  await assert.rejects(
    () => elHandle.$('.dup'),
    /strict mode violation: "\.dup" resolved to 2 elements/
  );
  const childRelaxed = await elHandle.$('.dup', { strict: false });
  assert.ok(childRelaxed);
  await childRelaxed.dispose();

  // 6. Child page attached via BrowserContextImpl inherits strictSelectors.
  const childPage = await ctx.attachChildSession('sess-child', { width: 800, height: 600 });
  assert.equal(childPage.isStrictSelectors(), true);
  await childPage.close().catch(() => {});
  await ctx.close().catch(() => {});
});

test('security & review regressions: header/method validation (CVE-2018-12116), strict HTTP/1.1 framing, zip-bomb cap, and bodyless POST', async () => {
  // 1. Unicode-to-Latin1 CRLF injection (\u010d\u010a) rejected in context options and request headers/methods.
  await assert.rejects(
    () => createStandaloneRequestContext({ userAgent: 'Agent\u010d\u010aX-Inject: 1' }),
    /CR, LF, or NUL/
  );
  await assert.rejects(
    () => createStandaloneRequestContext({ httpCredentials: { username: 'u\u010d', password: 'p' } }),
    /CR, LF, or NUL/
  );

  // Raw TCP server acting as a local HTTP proxy so requests go through nodeTransportFetch / sendHttp1OverSocket.
  let nextRawResponse = () => Buffer.from('HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok', 'latin1');
  const seenRequests = [];
  const rawSockets = new Set();
  const rawServer = net.createServer((sock) => {
    rawSockets.add(sock);
    sock.once('close', () => rawSockets.delete(sock));
    let reqData = '';
    sock.on('data', (chunk) => {
      reqData += chunk.toString('latin1');
      const hdrEnd = reqData.indexOf('\r\n\r\n');
      if (hdrEnd < 0) return;
      seenRequests.push(reqData.slice(0, hdrEnd));
      const reply = nextRawResponse(reqData.slice(0, hdrEnd));
      sock.end(reply);
    });
    sock.on('error', () => {});
  });
  const { port: rawPort } = await listenServer(rawServer);

  const ctx = await createStandaloneRequestContext({
    proxy: { server: `http://127.0.0.1:${rawPort}` },
  });

  try {
    // Reject Unicode \u010d\u010a header value, invalid header name, and invalid method.
    await assert.rejects(
      () => ctx.get('http://example.test/ok', { headers: { 'X-Test': 'val\u010d\u010aInjected: 1' } }),
      /Invalid HTTP header value/
    );
    await assert.rejects(
      () => ctx.get('http://example.test/ok', { headers: { 'Bad Header': 'val' } }),
      /Invalid HTTP header name/
    );
    await assert.rejects(
      () => ctx.fetch('http://example.test/ok', { method: 'GET /evil HTTP/1.1' }),
      /Invalid HTTP method/
    );

    // 2. Conflicting Content-Length headers rejected.
    nextRawResponse = () =>
      Buffer.from(
        'HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 10\r\n\r\nhello',
        'latin1'
      );
    await assert.rejects(
      () => ctx.get('http://example.test/conflict-cl'),
      /Invalid Content-Length header/
    );

    // 3. Both Transfer-Encoding and Content-Length rejected.
    nextRawResponse = () =>
      Buffer.from(
        'HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\n\r\n5\r\nhello\r\n0\r\n\r\n',
        'latin1'
      );
    await assert.rejects(
      () => ctx.get('http://example.test/te-and-cl'),
      /Transfer-Encoding and Content-Length/
    );

    // 4. Bogus Transfer-Encoding values rejected.
    for (const badTe of ['notchunked', 'chunked, gzip', 'chunked, chunked']) {
      nextRawResponse = () =>
        Buffer.from(`HTTP/1.1 200 OK\r\nTransfer-Encoding: ${badTe}\r\n\r\n0\r\n\r\n`, 'latin1');
      await assert.rejects(
        () => ctx.get('http://example.test/bad-te'),
        /Invalid Transfer-Encoding/
      );
    }

    // 5. Invalid chunk size token "10xyz" rejected (parseInt used to silently parse 0x10).
    nextRawResponse = () =>
      Buffer.from(
        'HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n10xyz\r\n0123456789abcdef\r\n0\r\n\r\n',
        'latin1'
      );
    await assert.rejects(
      () => ctx.get('http://example.test/bad-chunk'),
      /Invalid HTTP chunk size/
    );

    // 6. 101 Switching Protocols rejected cleanly with descriptive error.
    nextRawResponse = () =>
      Buffer.from(
        'HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n',
        'latin1'
      );
    await assert.rejects(
      () => ctx.get('http://example.test/upgrade'),
      /101 Switching Protocols/
    );

    // 7. Excessive 1xx interim responses (>16) rejected.
    nextRawResponse = () =>
      Buffer.from(
        'HTTP/1.1 100 Continue\r\n\r\n'.repeat(17) + 'HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok',
        'latin1'
      );
    await assert.rejects(
      () => ctx.get('http://example.test/too-many-1xx'),
      /interim 1xx/
    );

    // 8. Excessive Content-Encoding chain (>5) rejected.
    nextRawResponse = () =>
      Buffer.from(
        'HTTP/1.1 200 OK\r\nContent-Encoding: gzip, gzip, gzip, gzip, gzip, gzip\r\nContent-Length: 2\r\n\r\nab',
        'latin1'
      );
    await assert.rejects(
      () => ctx.get('http://example.test/too-many-enc'),
      /Content-Encoding chain exceeds/
    );

    // 9. Zip-bomb decompression cap (101 MiB of zeros compresses to ~100 KiB).
    const bombGz = await new Promise((resolve, reject) => {
      const gz = zlib.createGzip({ level: 1 });
      const parts = [];
      gz.on('data', (c) => parts.push(c));
      gz.on('end', () => resolve(Buffer.concat(parts)));
      gz.on('error', reject);
      const zeroMb = Buffer.alloc(1024 * 1024);
      for (let i = 0; i < 101; i++) gz.write(zeroMb);
      gz.end();
    });
    nextRawResponse = () =>
      Buffer.concat([
        Buffer.from(
          `HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: ${bombGz.length}\r\n\r\n`,
          'latin1'
        ),
        bombGz,
      ]);
    await assert.rejects(
      () => ctx.get('http://example.test/zip-bomb'),
      (err) => err instanceof RangeError || /ERR_BUFFER_TOO_LARGE|maximum size|Buffer larger/i.test(String(err))
    );

    // 10. Caller Connection: keep-alive is overridden to Connection: close so close-delimited responses complete cleanly,
    //     and bodyless POST sends Content-Length: 0 while stripping caller CL/TE.
    seenRequests.length = 0;
    nextRawResponse = (reqHdr) => {
      const hasClose = /\r\nconnection:\s*close\b/i.test(reqHdr);
      const body = hasClose ? 'close-delimited-ok' : 'unexpected-keep-alive';
      return Buffer.from(`HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\n${body}`, 'latin1');
    };
    const rClose = await ctx.get('http://example.test/close-delimited', {
      headers: { Connection: 'keep-alive' },
    });
    assert.equal(rClose.status(), 200);
    assert.equal(await rClose.text(), 'close-delimited-ok');

    seenRequests.length = 0;
    nextRawResponse = () =>
      Buffer.from('HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok', 'latin1');
    const rPost = await ctx.post('http://example.test/empty-post', {
      headers: {
        'Content-Length': '999',
        'Transfer-Encoding': 'chunked',
        Connection: 'keep-alive',
      },
    });
    assert.equal(rPost.status(), 200);
    const postHdr = seenRequests[0];
    assert.match(postHdr, /\r\ncontent-length:\s*0(?:\r\n|$)/i);
    assert.doesNotMatch(postHdr, /\r\ntransfer-encoding:/i);
    assert.match(postHdr, /\r\nconnection:\s*close(?:\r\n|$)/i);
  } finally {
    await ctx.dispose();
    for (const s of rawSockets) s.destroy();
    await closeServer(rawServer);
  }
});

test('security & review regressions: cross-origin credential non-leak (omitted origin), cross-protocol & :0 port rejection, shouldBypassProxy IPv6/ReDoS, multi-Digest, and context.close() request disposal', async () => {
  // 1. shouldBypassProxy: <local> does NOT bypass public IPv6, still bypasses ::1 & intranet; multi-* glob is linear.
  assert.equal(shouldBypassProxy(new URL('http://[2606:4700:4700::1111]/'), '<local>'), false);
  assert.equal(shouldBypassProxy(new URL('http://[::1]:8080/'), '<local>'), true);
  assert.equal(shouldBypassProxy(new URL('http://intranet/'), '<local>'), true);

  const evilPattern = '*a'.repeat(25) + 'b';
  const longHost = 'a'.repeat(500) + '.example.com';
  const t0 = Date.now();
  assert.equal(shouldBypassProxy(new URL(`http://${longHost}/`), evilPattern), false);
  assert.ok(Date.now() - t0 < 200, 'wildcard bypass check must run in linear time without ReDoS');

  // 2. Cross-origin redirect credential non-leak when httpCredentials.origin is omitted,
  //    plus cross-protocol (gopher://) and explicit :0 port rejection,
  //    plus multiple WWW-Authenticate: Digest challenges (unsupported first -> SHA-256 second) & -sess cnonce.
  const serverBSeen = [];
  const serverB = http.createServer((req, res) => {
    serverBSeen.push({
      url: req.url,
      auth: req.headers['authorization'] ?? null,
      host: req.headers['host'] ?? null,
    });
    if (req.url === '/challenge' && !req.headers['authorization']) {
      res.writeHead(401, { 'www-authenticate': 'Basic realm="serverB"' });
      res.end('unauthorized');
      return;
    }
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ auth: req.headers['authorization'] ?? null, host: req.headers['host'] ?? null }));
  });
  const { port: portB } = await listenServer(serverB);
  const originB = `http://127.0.0.1:${portB}`;

  const digestNonce = 'multi-nonce-123';
  const digestRealm = 'multi-realm';
  function verifyMultiDigest(authHeader, method, uri, algName, expectNoQopSess = false) {
    if (!authHeader || !authHeader.startsWith('Digest ')) return false;
    const fields = {};
    for (const m of authHeader.slice(7).matchAll(/(\w+)=(?:"([^"]*)"|([^,\s]+))/g)) {
      fields[m[1].toLowerCase()] = m[2] ?? m[3];
    }
    const hashAlg = algName === 'SHA-512-256' ? 'sha512-256' : 'sha256';
    const H = (s) => crypto.createHash(hashAlg).update(s).digest('hex');
    let ha1 = H(`bob:${digestRealm}:p@ss`);
    if (expectNoQopSess) {
      if (!fields.cnonce) return false;
      ha1 = H(`${ha1}:${digestNonce}:${fields.cnonce}`);
      const ha2 = H(`${method}:${uri}`);
      const expected = H(`${ha1}:${digestNonce}:${ha2}`);
      return fields.response === expected;
    }
    const ha2 = H(`${method}:${uri}`);
    const expected = H(`${ha1}:${digestNonce}:${fields.nc}:${fields.cnonce}:auth:${ha2}`);
    return fields.response === expected && fields.qop === 'auth';
  }

  const serverA = http.createServer((req, res) => {
    if (req.url === '/redir-b') {
      res.writeHead(302, { location: `${originB}/landed` });
      res.end();
      return;
    }
    if (req.url === '/redir-b-401') {
      res.writeHead(302, { location: `${originB}/challenge` });
      res.end();
      return;
    }
    if (req.url === '/redir-gopher') {
      res.writeHead(302, { location: 'gopher://127.0.0.1:70/1' });
      res.end();
      return;
    }
    if (req.url === '/redir-port0') {
      res.writeHead(302, { location: 'http://127.0.0.1:0/bad' });
      res.end();
      return;
    }
    if (req.url === '/multi-digest') {
      if (verifyMultiDigest(req.headers['authorization'], req.method, req.url, 'SHA-256')) {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ ok: true }));
      } else {
        // First challenge uses unsupported algorithm; second uses SHA-256.
        res.writeHead(401, {
          'www-authenticate': [
            `Digest realm="${digestRealm}", nonce="bad", algorithm=UNSUPPORTED-ALG, qop="auth"`,
            `Digest realm="${digestRealm}", nonce="${digestNonce}", algorithm=SHA-256, qop="auth"`,
          ].join(', '),
        });
        res.end('need digest');
      }
      return;
    }
    if (req.url === '/digest-sha512-256-sess') {
      if (verifyMultiDigest(req.headers['authorization'], req.method, req.url, 'SHA-512-256', true)) {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ ok: true, sess: true }));
      } else {
        res.writeHead(401, {
          'www-authenticate': `Digest realm="${digestRealm}", nonce="${digestNonce}", algorithm=SHA-512-256-sess`,
        });
        res.end('need sha512-256-sess');
      }
      return;
    }
    res.writeHead(200);
    res.end('ok');
  });
  const { port: portA } = await listenServer(serverA);
  const originA = `http://127.0.0.1:${portA}`;

  try {
    // Omitted httpCredentials.origin + send: 'always': cross-origin redirect must NOT send credentials proactively OR retry 401!
    const ctxAlways = await createStandaloneRequestContext({
      baseURL: originA,
      httpCredentials: { username: 'bob', password: 'p@ss', send: 'always' },
    });
    serverBSeen.length = 0;
    const rLand = await ctxAlways.get('/redir-b');
    assert.equal(rLand.status(), 200);
    assert.equal((await rLand.json()).auth, null);
    assert.equal(serverBSeen.length, 1);
    assert.equal(serverBSeen[0].auth, null);

    serverBSeen.length = 0;
    const r401 = await ctxAlways.get('/redir-b-401');
    assert.equal(r401.status(), 401);
    // Must NOT retry 401 on cross-origin B!
    assert.equal(serverBSeen.length, 1);
    assert.equal(serverBSeen[0].auth, null);
    await ctxAlways.dispose();

    // Reactive (default send: 'unauthorized'): cross-origin redirect to 401 must NOT retry with credentials,
    // AND multi-Digest fallback + SHA-512-256-sess without qop (emitting cnonce) succeed on same origin!
    const ctxReactive = await createStandaloneRequestContext({
      baseURL: originA,
      httpCredentials: { username: 'bob', password: 'p@ss' },
    });
    serverBSeen.length = 0;
    const rReactive401 = await ctxReactive.get('/redir-b-401');
    assert.equal(rReactive401.status(), 401);
    assert.equal(serverBSeen.length, 1);
    assert.equal(serverBSeen[0].auth, null);

    const rMulti = await ctxReactive.get('/multi-digest');
    assert.equal(rMulti.status(), 200);
    assert.equal((await rMulti.json()).ok, true);

    const rSess = await ctxReactive.get('/digest-sha512-256-sess');
    assert.equal(rSess.status(), 200);
    assert.equal((await rSess.json()).sess, true);

    // Non-http/https redirect (gopher://) and explicit :0 port rejected.
    await assert.rejects(() => ctxReactive.get('/redir-gopher'), /Unsupported URL protocol/);
    await assert.rejects(() => ctxReactive.get('/redir-port0'), /Invalid URL port/);
    await assert.rejects(() => ctxReactive.get('http://127.0.0.1:0/direct'), /Invalid URL port/);
    await ctxReactive.dispose();

    // 3. BrowserContextImpl.close() disposes context.request.
    const fakeClient = {
      send: async () => ({ data: {} }),
      setSessionSlowMo() {},
      setSessionHook() {},
      close() {},
    };
    const fakePage = new PageImpl(fakeClient, '', 'sess-close-req', {});
    const bctx = new BrowserContextImpl(fakePage);
    bctx.request = await createStandaloneRequestContext({
      baseURL: originA,
      httpCredentials: { username: 'bob', password: 'p@ss' },
    });
    await bctx.close();
    await assert.rejects(
      () => bctx.request.get('/ok'),
      /Browser context closed|disposed/i
    );
  } finally {
    await Promise.all([closeServer(serverA), closeServer(serverB)]);
  }
});
