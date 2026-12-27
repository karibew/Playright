import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { describe, it } from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { DaemonSocketClient } from '../src/ipc.ts';
import { redactBodyTextCanonical, redactSecrets, redactUrl } from '../src/audits/redact.ts';
import { test } from '../src/index.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const pkgRoot = path.resolve(__dirname, '..');
const distIndexUrl = JSON.stringify(pathToFileURL(path.join(pkgRoot, 'dist', 'index.js')).href);
const distWorkerJs = path.join(pkgRoot, 'dist', 'worker.js');

interface RecordedRpc {
  type: string;
  args?: unknown;
}

async function startMockDaemon(
  sockPath: string,
  opts: { visitedRoutes?: string[]; chunkedBytes?: number[] } = {}
): Promise<{ server: net.Server; commands: RecordedRpc[] }> {
  const commands: RecordedRpc[] = [];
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
        const cmdType = String(req.command?.type ?? '');
        commands.push({ type: cmdType, args: req.command?.args });

        let payload: unknown = {};
        let visitedRoutes: string[] | undefined;
        if (cmdType === 'lease_test_context') {
          payload = { session_id: 'mock-sess', url: 'about:blank' };
        } else if (cmdType === 'eval') {
          payload = { __pr_val: 42, __pr_url: 'http://example.test/from-eval' };
        } else if (cmdType === 'release_test_context') {
          payload = [];
          visitedRoutes = opts.visitedRoutes;
        } else if (cmdType === 'status') {
          payload = { ok: true, blob: 'x'.repeat(4096) };
        }

        const respObj: Record<string, unknown> = {
          protocol_version: 1,
          request_id: req.request_id,
          session_id: req.session_id ?? 'mock-sess',
          status: 'ok',
          elapsed_ms: 0,
          data: { kind: 'ack', payload },
          ...(cmdType !== 'release_test_context'
            ? { page_url: { url: 'http://example.test/stamped', seq: commands.length } }
            : {}),
          ...(visitedRoutes ? { visited_routes: visitedRoutes } : {}),
        };
        const body = Buffer.from(JSON.stringify(respObj), 'utf8');
        const hdr = Buffer.alloc(4);
        hdr.writeUInt32LE(body.length, 0);
        const full = Buffer.concat([hdr, body]);
        if (opts.chunkedBytes && opts.chunkedBytes.length > 0) {
          let off = 0;
          let idx = 0;
          const sendNext = () => {
            if (off >= full.length || socket.destroyed) return;
            const size = opts.chunkedBytes![idx++ % opts.chunkedBytes!.length];
            const slice = full.subarray(off, Math.min(full.length, off + size));
            off += slice.length;
            socket.write(slice);
            if (off < full.length) setImmediate(sendNext);
          };
          sendNext();
        } else {
          socket.write(full);
        }
      }
    });
  });
  await new Promise<void>((resolve) => server.listen(sockPath, resolve));
  return { server, commands };
}

describe('SDK performance optimizations', () => {
  it('lazily skips warmEngine and browser leasing for non-browser tests, drops response polling, and folds ReleaseTestContext visited_routes', async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-lazy-worker-'));
    const sockPath = path.join(tmpDir, 'mock.sock');
    const { server, commands } = await startMockDaemon(sockPath, {
      visitedRoutes: ['/dashboard', '/api/orders'],
    });

    const specPath = path.join(tmpDir, 'lazy.spec.mjs');
    fs.writeFileSync(
      specPath,
      `import { test, expect } from ${distIndexUrl};

test('pure computation does not lease browser', () => {
  expect(2 + 2).toBe(4);
});

test('request-only test does not lease browser', ({ request }) => {
  expect(typeof request.get).toBe('function');
});

test('page test leases lazily, skips get_network and post-eval page_url query', async ({ page }) => {
  const val = await page.evaluate(() => 42);
  expect(val).toBe(42);
  expect(page.url()).toBe('http://example.test/from-eval');
});
`,
      'utf8'
    );

    const job = {
      socketPath: sockPath,
      specFiles: [specPath],
      resultsDir: path.join(tmpDir, 'results'),
      retries: 0,
      updateSnapshots: false,
      workerIndex: 0,
    };

    try {
      const res = await new Promise<{ status: number | null; stdout: string; stderr: string }>(
        (resolve, reject) => {
          const child = spawn(process.execPath, [distWorkerJs], {
            env: { ...process.env, PLAYRIGHT_WORKER_JOB: JSON.stringify(job) },
            stdio: ['ignore', 'pipe', 'pipe'],
          });
          let stdout = '';
          let stderr = '';
          child.stdout.on('data', (c) => {
            stdout += c.toString('utf8');
          });
          child.stderr.on('data', (c) => {
            stderr += c.toString('utf8');
          });
          const timer = setTimeout(() => {
            child.kill('SIGKILL');
            reject(new Error(`worker timed out\nstdout:\n${stdout}\nstderr:\n${stderr}`));
          }, 15_000);
          child.on('close', (code) => {
            clearTimeout(timer);
            resolve({ status: code, stdout, stderr });
          });
        }
      );

      assert.equal(res.status, 0, `worker failed:\nstdout:\n${res.stdout}\nstderr:\n${res.stderr}`);
      const results = res.stdout
        .split('\n')
        .filter((l) => l.startsWith('__PR_EVENT__:'))
        .map((l) => JSON.parse(l.slice('__PR_EVENT__:'.length)))
        .filter((ev) => ev.type === 'test_result');

      assert.equal(results.length, 3);
      for (const r of results) {
        assert.equal(r.status, 'passed', `${r.title}: ${r.errorMessage ?? ''}`);
      }

      // Only the 3rd test (`{ page }`) triggered warmEngine (bare `{ engine }`) and leased a
      // test context (with `javascript_enabled`); the pure & `{ request }` tests leased 0!
      const leases = commands.filter((c) => c.type === 'lease_test_context');
      const warmupLeases = leases.filter(
        (c) => !('javascript_enabled' in ((c.args as Record<string, unknown>) ?? {}))
      );
      const testLeases = leases.filter(
        (c) => 'javascript_enabled' in ((c.args as Record<string, unknown>) ?? {})
      );
      assert.equal(
        warmupLeases.length,
        1,
        `expected 1 lazy warmEngine lease, got: ${JSON.stringify(commands)}`
      );
      assert.equal(
        testLeases.length,
        1,
        `expected 1 test context lease (only for { page }), got: ${JSON.stringify(commands)}`
      );
      // Unconditional `context.on('response')` is gone: 0 get_network calls!
      assert.equal(
        commands.filter((c) => c.type === 'get_network').length,
        0,
        `expected 0 get_network calls, got: ${JSON.stringify(commands)}`
      );
      // `page.evaluate()` no longer issues a trailing `locator_query { query: 'page_url' }`!
      assert.equal(
        commands.filter((c) => c.type === 'locator_query').length,
        0,
        `expected 0 locator_query calls, got: ${JSON.stringify(commands)}`
      );
      // `ReleaseTestContext` visited_routes were folded into the test result!
      const pageResult = results[2];
      assert.ok(Array.isArray(pageResult.visitedRoutes));
      assert.ok(pageResult.visitedRoutes.includes('/dashboard'));
      assert.ok(pageResult.visitedRoutes.includes('/api/orders'));
      assert.ok(pageResult.visitedRoutes.includes('/from-eval'));
    } finally {
      server.close();
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  it('sends zero warmEngine or browser-lease RPCs for a pure/request-only spec file', async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-nobrowser-worker-'));
    const sockPath = path.join(tmpDir, 'mock.sock');
    const { server, commands } = await startMockDaemon(sockPath);

    const specPath = path.join(tmpDir, 'nobrowser.spec.mjs');
    fs.writeFileSync(
      specPath,
      `import { test, expect } from ${distIndexUrl};

test('pure', () => {
  expect(1 + 1).toBe(2);
});

test('request only', ({ request }) => {
  expect(typeof request.fetch).toBe('function');
});
`,
      'utf8'
    );

    const job = {
      socketPath: sockPath,
      specFiles: [specPath],
      resultsDir: path.join(tmpDir, 'results'),
      retries: 0,
      updateSnapshots: false,
      workerIndex: 0,
    };

    try {
      const res = await new Promise<{ status: number | null; stdout: string; stderr: string }>(
        (resolve, reject) => {
          const child = spawn(process.execPath, [distWorkerJs], {
            env: { ...process.env, PLAYRIGHT_WORKER_JOB: JSON.stringify(job) },
            stdio: ['ignore', 'pipe', 'pipe'],
          });
          let stdout = '';
          let stderr = '';
          child.stdout.on('data', (c) => {
            stdout += c.toString('utf8');
          });
          child.stderr.on('data', (c) => {
            stderr += c.toString('utf8');
          });
          const timer = setTimeout(() => {
            child.kill('SIGKILL');
            reject(new Error(`worker timed out\nstdout:\n${stdout}\nstderr:\n${stderr}`));
          }, 15_000);
          child.on('close', (code) => {
            clearTimeout(timer);
            resolve({ status: code, stdout, stderr });
          });
        }
      );

      assert.equal(res.status, 0, `worker failed:\nstdout:\n${res.stdout}\nstderr:\n${res.stderr}`);
      assert.equal(
        commands.filter((c) => c.type === 'lease_test_context').length,
        0,
        `expected 0 lease_test_context RPCs (no warmup, no browser lease), got: ${JSON.stringify(commands)}`
      );
    } finally {
      server.close();
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  it('caches scope:worker fixtures across tests and persistent worker jobs and tears down cleanly on shutdown', async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-persistent-worker-'));
    const sockPath = path.join(tmpDir, 'mock.sock');
    const logPath = path.join(tmpDir, 'lifecycle.log');
    const { server } = await startMockDaemon(sockPath);

    const specPath = path.join(tmpDir, 'worker-scope.spec.mjs');
    fs.writeFileSync(
      specPath,
      `import fs from 'node:fs';
import { test as base, expect } from ${distIndexUrl};

let setupCount = 0;
const test = base.extend({
  sharedDb: [async ({}, use) => {
    setupCount++;
    fs.appendFileSync(${JSON.stringify(logPath)}, 'setup:' + setupCount + '\\n');
    await use({ id: setupCount });
    fs.appendFileSync(${JSON.stringify(logPath)}, 'teardown:' + setupCount + '\\n');
  }, { scope: 'worker' }],
});

test('first test', ({ sharedDb }) => {
  expect(sharedDb.id).toBe(1);
});

test('second test', ({ sharedDb }) => {
  expect(sharedDb.id).toBe(1);
});
`,
      'utf8'
    );

    try {
      const res = await new Promise<{ status: number | null; stdout: string; stderr: string }>(
        (resolve, reject) => {
          const childEnv: Record<string, string | undefined> = {
            ...process.env,
            PLAYRIGHT_WORKER_PERSISTENT: '1',
          };
          delete childEnv.PLAYRIGHT_WORKER_JOB;
          const child = spawn(process.execPath, [distWorkerJs], {
            env: childEnv,
            stdio: ['pipe', 'pipe', 'pipe'],
          });
          let stdout = '';
          let stderr = '';
          let jobDones = 0;
          child.stdout.on('data', (c) => {
            stdout += c.toString('utf8');
            const completeLines = stdout.split('\n').slice(0, -1);
            const doneCount = completeLines.filter((l) => {
              if (!l.startsWith('__PR_EVENT__:')) return false;
              try {
                return JSON.parse(l.slice('__PR_EVENT__:'.length)).type === 'job_done';
              } catch {
                return false;
              }
            }).length;
            if (doneCount === 1 && jobDones === 0) {
              jobDones = 1;
              child.stdin.write(
                JSON.stringify({
                  type: 'run',
                  job: {
                    socketPath: sockPath,
                    specFiles: [specPath],
                    onlyTestIds: [2],
                    resultsDir: path.join(tmpDir, 'results-2'),
                    retries: 0,
                    updateSnapshots: false,
                    workerIndex: 0,
                  },
                }) + '\n'
              );
            } else if (doneCount === 2 && jobDones === 1) {
              jobDones = 2;
              child.stdin.write(JSON.stringify({ type: 'shutdown' }) + '\n');
              child.stdin.end();
            }
          });
          child.stderr.on('data', (c) => {
            stderr += c.toString('utf8');
          });
          const timer = setTimeout(() => {
            child.kill('SIGKILL');
            reject(new Error(`persistent worker timed out\nstdout:\n${stdout}\nstderr:\n${stderr}`));
          }, 15_000);
          child.on('close', (code) => {
            clearTimeout(timer);
            resolve({ status: code, stdout, stderr });
          });

          // Send job 1 (test id 1)
          child.stdin.write(
            JSON.stringify({
              type: 'run',
              job: {
                socketPath: sockPath,
                specFiles: [specPath],
                onlyTestIds: [1],
                resultsDir: path.join(tmpDir, 'results-1'),
                retries: 0,
                updateSnapshots: false,
                workerIndex: 0,
              },
            }) + '\n'
          );
        }
      );

      assert.equal(res.status, 0, `persistent worker failed:\nstdout:\n${res.stdout}\nstderr:\n${res.stderr}`);
      const events = res.stdout
        .split('\n')
        .filter((l) => l.startsWith('__PR_EVENT__:'))
        .map((l) => JSON.parse(l.slice('__PR_EVENT__:'.length)));
      const testResults = events.filter((e) => e.type === 'test_result');
      const jobDoneEvents = events.filter((e) => e.type === 'job_done');

      assert.equal(testResults.length, 2);
      assert.equal(testResults[0].status, 'passed');
      assert.equal(testResults[1].status, 'passed');
      assert.equal(jobDoneEvents.length, 2);
      assert.equal(jobDoneEvents[0].ok, true);
      assert.equal(jobDoneEvents[1].ok, true);

      const lifecycle = fs.readFileSync(logPath, 'utf8').trim().split('\n');
      assert.deepEqual(lifecycle, ['setup:1', 'teardown:1']);
    } finally {
      server.close();
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  it('DaemonSocketClient chunked RX buffer reassembles split length headers and large frames cleanly', async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-ipc-chunks-'));
    const sockPath = path.join(tmpDir, 'chunked.sock');
    const { server } = await startMockDaemon(sockPath, { chunkedBytes: [1, 2, 1, 7, 13, 64] });
    const client = new DaemonSocketClient(sockPath);
    try {
      const resp = await client.send('default', 'status');
      const payload = resp.data?.payload as { ok: boolean; blob: string };
      assert.equal(payload.ok, true);
      assert.equal(payload.blob.length, 4096);
    } finally {
      client.close();
      server.close();
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  it('canonical redactor covers all secret classes across URLs, inline text, and bodies', () => {
    const redacted = redactSecrets(
      'Bearer tok_abc123456789 sk_live_1234567890abcdef AKIAIOSFODNN7EXAMPLE <input type="password" value="s3cr3t">'
    );
    assert.ok(!redacted.includes('tok_abc123456789'));
    assert.ok(!redacted.includes('sk_live_'));
    assert.ok(!redacted.includes('AKIAIOSFODNN7EXAMPLE'));
    assert.ok(!redacted.includes('s3cr3t'));

    const url = redactUrl('https://u:p@example.com/cb?api_key=k123&ok=1#id_token=t999');
    assert.ok(!url.includes('k123'));
    assert.ok(!url.includes('t999'));
    assert.ok(url.includes('ok=1'));

    const body = redactBodyTextCanonical('{"cvv":999,"password":"pw","ok":true}', 'application/json');
    assert.ok(!body.includes('999'));
    assert.ok(!body.includes('"pw"'));
    assert.ok(body.includes('"ok":true'));
  });

  it('lazily caches test.extend() modifier accessors (.skip, .only, .fixme, .fail)', () => {
    const ext = test.extend<{ x: number }>({
      x: [1, { option: true }],
    });
    assert.strictEqual(ext.skip, ext.skip);
    assert.strictEqual(ext.only, ext.only);
    assert.strictEqual(ext.fixme, ext.fixme);
    assert.strictEqual(ext.fail, ext.fail);
    assert.notStrictEqual(ext.skip, ext.only);
  });
});
