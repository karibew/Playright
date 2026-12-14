import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import fs from 'node:fs';
import https from 'node:https';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { describe, it } from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';
import zlib from 'node:zlib';

import {
  abortRunningTest,
  beginTestAbortScope,
  endTestAbortScope,
  TestAbortedError,
} from '../src/ipc.ts';
import { APIRequestContextImpl, PageImpl } from '../src/page.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const pkgRoot = path.resolve(__dirname, '..');
const distIndexJs = path.join(pkgRoot, 'dist', 'index.js');
const distIndexDts = path.join(pkgRoot, 'dist', 'index.d.ts');
const distWorkerJs = path.join(pkgRoot, 'dist', 'worker.js');

describe('v0.3.10 SDK audit regressions', () => {
  it('M3: dist/index.d.ts declares selectors value export and dist/index.js exports it', async () => {
    const dts = fs.readFileSync(distIndexDts, 'utf8');
    assert.match(
      dts,
      /^export declare const selectors: Selectors;$/m,
      'dist/index.d.ts must export `selectors: Selectors`'
    );
    assert.match(
      dts,
      /^export interface Selectors \{/m,
      'dist/index.d.ts must declare `interface Selectors`'
    );

    const mod = await import(pathToFileURL(distIndexJs).href);
    assert.equal(typeof mod.selectors?.setTestIdAttribute, 'function');
  });

  it('M4: beforeAll selectors.setTestIdAttribute persists into tests without leaking across files', async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-m4-'));
    const sockPath = path.join(tmpDir, 'd.sock');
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
          const payload =
            req.command?.type === 'lease_test_context'
              ? { session_id: 'mock-sess', url: 'about:blank' }
              : {};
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
    await new Promise((resolve) => server.listen(sockPath, resolve));

    const runWorker = (job) =>
      new Promise((resolve, reject) => {
        const child = spawn(process.execPath, [distWorkerJs], {
          env: { ...process.env, PLAYRIGHT_WORKER_JOB: JSON.stringify(job) },
          stdio: ['ignore', 'pipe', 'pipe'],
        });
        let stdout = '';
        let stderr = '';
        child.stdout.on('data', (c) => { stdout += c.toString('utf8'); });
        child.stderr.on('data', (c) => { stderr += c.toString('utf8'); });
        const timer = setTimeout(() => {
          child.kill('SIGKILL');
          reject(new Error(`worker timed out\nstdout:\n${stdout}\nstderr:\n${stderr}`));
        }, 15_000);
        child.on('close', (code) => {
          clearTimeout(timer);
          resolve({ status: code, stdout, stderr });
        });
      });

    try {
      const indexUrl = JSON.stringify(pathToFileURL(distIndexJs).href);
      const spec1 = path.join(tmpDir, 'first.spec.mjs');
      const spec2 = path.join(tmpDir, 'second.spec.mjs');

      fs.writeFileSync(
        spec1,
        `import { test, expect, selectors } from ${indexUrl};
const KEY = Symbol.for('playright.testIdAttribute');

test.beforeAll(() => {
  selectors.setTestIdAttribute('data-qa');
});

test('sees selectors.setTestIdAttribute from beforeAll', () => {
  expect(globalThis[KEY]).toBe('data-qa');
});

test.describe('playwright.selectors in beforeAll', () => {
  test.beforeAll(({ playwright }) => {
    playwright.selectors.setTestIdAttribute('data-pw-hook');
  });

  test('sees playwright.selectors.setTestIdAttribute from beforeAll', () => {
    expect(globalThis[KEY]).toBe('data-pw-hook');
  });
});
`,
        'utf8'
      );

      fs.writeFileSync(
        spec2,
        `import { test, expect } from ${indexUrl};
const KEY = Symbol.for('playright.testIdAttribute');

test('does not leak custom testIdAttribute from previous file', () => {
  expect(globalThis[KEY] ?? 'data-testid').toBe('data-testid');
});
`,
        'utf8'
      );

      const res = await runWorker({
        socketPath: sockPath,
        specFiles: [spec1, spec2],
        resultsDir: path.join(tmpDir, 'out'),
        retries: 0,
        updateSnapshots: false,
        workerIndex: 0,
      });

      assert.equal(
        res.status,
        0,
        `worker exited with ${res.status}\nstdout:\n${res.stdout}\nstderr:\n${res.stderr}`
      );

      const results = res.stdout
        .split('\n')
        .filter((l) => l.startsWith('__PR_EVENT__:'))
        .map((l) => JSON.parse(l.slice('__PR_EVENT__:'.length)))
        .filter((e) => e.type === 'test_result');

      assert.equal(results.length, 3, `expected 3 test results, got ${results.length}`);
      for (const r of results) {
        assert.equal(
          r.status,
          'passed',
          `test "${r.title}" failed: ${r.errorMessage ?? 'unknown error'}`
        );
      }
    } finally {
      await new Promise((resolve) => server.close(resolve));
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  it('Minor #7: insecureHttpsFetch decompresses gzip, deflate (zlib + raw), and br responses', async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-m7-'));
    const keyPath = path.join(tmpDir, 'key.pem');
    const certPath = path.join(tmpDir, 'cert.pem');

    execFileSync(
      'openssl',
      [
        'req',
        '-x509',
        '-newkey',
        'rsa:2048',
        '-keyout',
        keyPath,
        '-out',
        certPath,
        '-days',
        '1',
        '-nodes',
        '-subj',
        '/CN=127.0.0.1',
      ],
      { stdio: 'ignore' }
    );

    const payload = JSON.stringify({ ok: true, message: 'hello compressed world' });
    const server = https.createServer(
      { key: fs.readFileSync(keyPath), cert: fs.readFileSync(certPath) },
      (req, res) => {
        if (req.url === '/gzip') {
          res.writeHead(200, {
            'Content-Type': 'application/json',
            'Content-Encoding': 'gzip',
          });
          res.end(zlib.gzipSync(payload));
        } else if (req.url === '/deflate') {
          res.writeHead(200, {
            'Content-Type': 'application/json',
            'Content-Encoding': 'deflate',
          });
          res.end(zlib.deflateSync(payload));
        } else if (req.url === '/deflate-raw') {
          res.writeHead(200, {
            'Content-Type': 'application/json',
            'Content-Encoding': 'deflate',
          });
          res.end(zlib.deflateRawSync(payload));
        } else if (req.url === '/br') {
          res.writeHead(200, {
            'Content-Type': 'application/json',
            'Content-Encoding': 'br',
          });
          res.end(zlib.brotliCompressSync(payload));
        } else if (req.url === '/empty') {
          res.writeHead(204, { 'Content-Encoding': 'gzip' });
          res.end();
        } else {
          res.writeHead(404);
          res.end('not found');
        }
      }
    );

    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
    const addr = server.address();
    const baseURL = `https://127.0.0.1:${addr.port}`;

    try {
      const api = new APIRequestContextImpl({ baseURL, ignoreHTTPSErrors: true });
      for (const ep of ['/gzip', '/deflate', '/deflate-raw', '/br']) {
        const resp = await api.get(ep);
        assert.equal(resp.status(), 200, `${ep} status`);
        assert.deepEqual(await resp.json(), { ok: true, message: 'hello compressed world' }, ep);
      }

      const emptyResp = await api.get('/empty');
      assert.equal(emptyResp.status(), 204);
      assert.equal(await emptyResp.text(), '');
    } finally {
      await new Promise((resolve) => server.close(resolve));
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  it('Minor #8: mouse.dblclick with delay > 0 aborts promptly on test timeout', async () => {
    const calls = [];
    const mockClient = {
      async send(_sessionId, type, payload) {
        calls.push({ type, payload });
        return { status: 'ok', data: { kind: 'ack', payload: {} } };
      },
    };
    const page = new PageImpl(mockClient, '/tmp/mock.sock', 'sess-dblclick', {});

    // First verify normal dblclick with short delay completes the full sequence.
    beginTestAbortScope();
    try {
      await page.mouse.dblclick(10, 20, { delay: 10 });
      assert.deepEqual(
        calls.map((c) => c.type),
        ['mouse_move', 'mouse_down', 'mouse_up', 'mouse_down', 'mouse_up']
      );
    } finally {
      endTestAbortScope();
    }

    // Now verify a long delay aborts immediately when the test times out.
    calls.length = 0;
    beginTestAbortScope();
    try {
      const started = Date.now();
      const timer = setTimeout(() => {
        abortRunningTest(new TestAbortedError('Test timeout exceeded'), ['sess-dblclick']);
      }, 30);

      await assert.rejects(
        () => page.mouse.dblclick(10, 20, { delay: 10_000 }),
        (err) => err instanceof TestAbortedError || err?.name === 'TestAbortedError'
      );
      clearTimeout(timer);

      const elapsed = Date.now() - started;
      assert.ok(elapsed < 1000, `dblclick took ${elapsed}ms instead of aborting promptly`);
    } finally {
      endTestAbortScope();
    }
  });
});
