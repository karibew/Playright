import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { describe, it } from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { DaemonSocketClient, onPageUrl } from '../src/ipc.ts';
import { ClockImpl } from '../src/clock.ts';
import { BrowserContextImpl, PageImpl } from '../src/page.ts';
import { redactBodyTextCanonical, redactSecrets, redactUrl } from '../src/audits/redact.ts';
import { expect, test } from '../src/index.ts';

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

    const fixturesPath = path.join(tmpDir, 'fixtures.mjs');
    fs.writeFileSync(
      fixturesPath,
      `import fs from 'node:fs';
import { test as base, expect } from ${distIndexUrl};

let setupCount = 0;
export const test = base.extend({
  sharedDb: [async ({}, use) => {
    setupCount++;
    fs.appendFileSync(${JSON.stringify(logPath)}, 'setup:' + setupCount + '\\n');
    await use({ id: setupCount });
    fs.appendFileSync(${JSON.stringify(logPath)}, 'teardown:' + setupCount + '\\n');
  }, { scope: 'worker' }],
});
export { expect };
`,
      'utf8'
    );

    const specPath = path.join(tmpDir, 'worker-scope.spec.mjs');
    fs.writeFileSync(
      specPath,
      `import { test, expect } from './fixtures.mjs';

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
      assert.equal(jobDoneEvents[0].had_failure, false);
      assert.equal(jobDoneEvents[1].ok, true);
      assert.equal(jobDoneEvents[1].had_failure, false);

      const lifecycle = fs.readFileSync(logPath, 'utf8').trim().split('\n');
      assert.deepEqual(lifecycle, ['setup:1', 'teardown:1']);
    } finally {
      server.close();
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  it('recreates scope:worker fixtures when describe test.use() option overrides change (Qual B-1)', async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-worker-opt-'));
    const sockPath = path.join(tmpDir, 'mock.sock');
    const logPath = path.join(tmpDir, 'opt-lifecycle.log');
    const { server } = await startMockDaemon(sockPath);

    const specPath = path.join(tmpDir, 'tenant.spec.mjs');
    fs.writeFileSync(
      specPath,
      `import fs from 'node:fs';
import { test as base, expect } from ${distIndexUrl};

const test = base.extend({
  tenant: ['default', { option: true, scope: 'worker' }],
  db: [async ({ tenant }, use) => {
    const val = 'db-for-' + tenant;
    fs.appendFileSync(${JSON.stringify(logPath)}, 'setup:' + val + '\\n');
    await use(val);
    fs.appendFileSync(${JSON.stringify(logPath)}, 'teardown:' + val + '\\n');
  }, { scope: 'worker' }],
});

test.describe('acme', () => {
  test.use({ tenant: 'acme' });
  test('acme 1', ({ db }) => {
    expect(db).toBe('db-for-acme');
  });
  test('acme 2 reuses cached acme db', ({ db }) => {
    expect(db).toBe('db-for-acme');
  });
});

test.describe('globex', () => {
  test.use({ tenant: 'globex' });
  test('globex 1 gets fresh globex db', ({ db }) => {
    expect(db).toBe('db-for-globex');
  });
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
      // PR #230's multi-pool `WorkerFixtures` keeps each option-partitioned logical worker
      // pool alive across suites (reusable if another suite matches) and disposes pools in
      // reverse creation (LIFO) order at worker shutdown.
      const lifecycle = fs.readFileSync(logPath, 'utf8').trim().split('\n');
      assert.deepEqual(lifecycle, [
        'setup:db-for-acme',
        'setup:db-for-globex',
        'teardown:db-for-globex',
        'teardown:db-for-acme',
      ]);
    } finally {
      server.close();
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  it('re-imports spec modules fresh per persistent job so module state resets and reports had_failure (Qual B-2)', async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-fresh-mod-'));
    const sockPath = path.join(tmpDir, 'mock.sock');
    const { server } = await startMockDaemon(sockPath);

    const specPath = path.join(tmpDir, 'stateful.spec.mjs');
    fs.writeFileSync(
      specPath,
      `import { test, expect } from ${distIndexUrl};

let count = 0;

test('module state resets across jobs', () => {
  count += 1;
  expect(count).toBe(1);
});

test('failing test sets had_failure', () => {
  expect(1).toBe(2);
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
          let stage = 0;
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
            if (doneCount === 1 && stage === 0) {
              stage = 1;
              // Re-run test id 1 on the exact same spec file in the same persistent worker
              child.stdin.write(
                JSON.stringify({
                  type: 'run',
                  job: {
                    socketPath: sockPath,
                    specFiles: [specPath],
                    onlyTestIds: [1],
                    resultsDir: path.join(tmpDir, 'results-2'),
                    retries: 0,
                    updateSnapshots: false,
                    workerIndex: 0,
                  },
                }) + '\n'
              );
            } else if (doneCount === 2 && stage === 1) {
              stage = 2;
              // Run failing test id 2 to verify `had_failure: true`
              child.stdin.write(
                JSON.stringify({
                  type: 'run',
                  job: {
                    socketPath: sockPath,
                    specFiles: [specPath],
                    onlyTestIds: [2],
                    resultsDir: path.join(tmpDir, 'results-3'),
                    retries: 0,
                    updateSnapshots: false,
                    workerIndex: 0,
                  },
                }) + '\n'
              );
            } else if (doneCount === 3 && stage === 2) {
              stage = 3;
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

      assert.equal(res.status, 0, `worker failed:\nstdout:\n${res.stdout}\nstderr:\n${res.stderr}`);
      const events = res.stdout
        .split('\n')
        .filter((l) => l.startsWith('__PR_EVENT__:'))
        .map((l) => JSON.parse(l.slice('__PR_EVENT__:'.length)));
      const testResults = events.filter((e) => e.type === 'test_result');
      const jobDones = events.filter((e) => e.type === 'job_done');

      assert.equal(testResults.length, 3);
      assert.equal(testResults[0].status, 'passed');
      assert.equal(testResults[1].status, 'passed');
      assert.equal(testResults[2].status, 'failed');
      assert.equal(jobDones.length, 3);
      assert.equal(jobDones[0].had_failure, false);
      assert.equal(jobDones[1].had_failure, false);
      assert.equal(jobDones[2].had_failure, true);
    } finally {
      server.close();
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  it('surfaces scope:worker teardown errors on persistent shutdown with worker_teardown_error and non-zero exit (Qual B-3)', async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-worker-td-err-'));
    const sockPath = path.join(tmpDir, 'mock.sock');
    const { server } = await startMockDaemon(sockPath);

    const specPath = path.join(tmpDir, 'teardown-boom.spec.mjs');
    fs.writeFileSync(
      specPath,
      `import { test as base, expect } from ${distIndexUrl};

const test = base.extend({
  explosive: [async ({}, use) => {
    await use('ready');
    throw new Error('BOOM_WORKER_TEARDOWN');
  }, { scope: 'worker' }],
});

test('passes body before worker teardown fails', ({ explosive }) => {
  expect(explosive).toBe('ready');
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
          let shutSent = false;
          child.stdout.on('data', (c) => {
            stdout += c.toString('utf8');
            if (!shutSent && stdout.includes('"type":"job_done"')) {
              shutSent = true;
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

          child.stdin.write(
            JSON.stringify({
              type: 'run',
              job: {
                socketPath: sockPath,
                specFiles: [specPath],
                resultsDir: path.join(tmpDir, 'results'),
                retries: 0,
                updateSnapshots: false,
                workerIndex: 0,
              },
            }) + '\n'
          );
        }
      );

      assert.notEqual(res.status, 0, 'persistent worker must exit non-zero on teardown failure');
      const events = res.stdout
        .split('\n')
        .filter((l) => l.startsWith('__PR_EVENT__:'))
        .map((l) => JSON.parse(l.slice('__PR_EVENT__:'.length)));
      const tdEvents = events.filter((e) => e.type === 'worker_teardown_error');
      assert.equal(tdEvents.length, 1, `expected worker_teardown_error event, got:\n${res.stdout}`);
      assert.match(String(tdEvents[0].error), /BOOM_WORKER_TEARDOWN/);
    } finally {
      server.close();
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  it('expect.poll refreshes page URLs on attempt 0 (no stale .not false-pass) and across multi-page popups (Qual S-2)', async () => {
    // 1. Stale `.not.toContain('/dashboard')` on attempt 0 must NOT false-pass
    let mainUrl = 'http://app.test/login';
    onPageUrl('poll-s2-single', {
      listener: (u) => {
        mainUrl = u;
      },
      refresh: async () => {
        mainUrl = 'http://app.test/dashboard';
      },
    });
    try {
      await assert.rejects(
        () =>
          expect
            .poll(() => mainUrl, { timeout: 100, intervals: [20] })
            .not.toContain('/dashboard'),
        /dashboard/
      );
    } finally {
      onPageUrl('poll-s2-single', null);
    }

    // 2. Multi-page (main + popup): even when `fn()` issues real daemon IPCs on `main`,
    // `popup` URLs must keep refreshing on subsequent iterations!
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-poll-s2-multi-'));
    const sockPath = path.join(tmpDir, 'mock.sock');
    const { server } = await startMockDaemon(sockPath);
    const client = new DaemonSocketClient(sockPath);
    let popupUrl = 'http://app.test/pending';
    let popupRefreshes = 0;

    onPageUrl('poll-s2-main', {
      listener: () => {},
      refresh: async () => {},
    });
    onPageUrl('poll-s2-popup', {
      listener: (u) => {
        popupUrl = u;
      },
      refresh: async () => {
        popupRefreshes++;
        if (popupRefreshes >= 3) {
          popupUrl = 'http://app.test/popup-done';
        }
      },
    });
    try {
      await expect
        .poll(
          async () => {
            // Issues a real daemon IPC that increments `pageUrlIpcCount` on every iteration
            await client.send('poll-s2-main', 'status');
            return popupUrl;
          },
          { timeout: 1000, intervals: [15] }
        )
        .toContain('/popup-done');
      assert.ok(popupRefreshes >= 3, `expected >= 3 popup refreshes, got ${popupRefreshes}`);
    } finally {
      onPageUrl('poll-s2-main', null);
      onPageUrl('poll-s2-popup', null);
      client.close();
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

  it('expect.poll resets fnDidIpc on every iteration so refreshing resumes after an IPC-free attempt', async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-poll-reset-'));
    const sockPath = path.join(tmpDir, 'mock.sock');
    const { server } = await startMockDaemon(sockPath);
    const client = new DaemonSocketClient(sockPath);
    let url = 'http://app.test/initial';
    let refreshes = 0;
    let pollCalls = 0;

    onPageUrl('poll-fnDidIpc-reset', {
      listener: () => {},
      refresh: async () => {
        refreshes++;
        // Attempt 0 refreshes (refreshes=1); attempt 1 skips refresh because attempt 0 did IPC;
        // attempt 2 MUST refresh again (refreshes=2) once attempt 1 did no IPC!
        if (refreshes >= 2) {
          url = 'http://app.test/refreshed-after-idle';
        }
      },
    });
    try {
      await expect
        .poll(
          async () => {
            pollCalls++;
            if (pollCalls === 1) {
              // Iteration 0 performs a daemon IPC -> fnDidIpc = true.
              await client.send('poll-fnDidIpc-reset', 'status');
            }
            // Iterations 1+ do NOT perform any IPC -> fnDidIpc must reset to false.
            return url;
          },
          { timeout: 1000, intervals: [15] }
        )
        .toContain('/refreshed-after-idle');
      assert.ok(refreshes >= 2, `expected >= 2 refreshes after idle iteration, got ${refreshes}`);
      assert.ok(pollCalls >= 3, `expected >= 3 poll iterations, got ${pollCalls}`);
    } finally {
      onPageUrl('poll-fnDidIpc-reset', null);
      client.close();
      server.close();
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  it('expect() uses shared prototype matchers (zero per-call closure allocation) and preserves withMessage + .not', () => {
    const a = expect(42);
    const b = expect(99);
    assert.strictEqual(Object.getPrototypeOf(a), Object.getPrototypeOf(b));
    assert.strictEqual(a.toBe, b.toBe);
    assert.strictEqual(a.toEqual, b.toEqual);
    assert.throws(() => expect(42, 'custom-msg').not.toBe(42), /custom-msg/);
    expect(42, 'custom-msg').not.toBe(43);
  });

  it('deduplicates concurrent lazy-import init in routeWebSocket (page & context) and ClockImpl (Qual S-2 / M-7)', async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-lazy-race-'));
    const sockPath = path.join(tmpDir, 'race.sock');
    const commands: RecordedRpc[] = [];
    let initScriptCompleted = false;
    const server = net.createServer((socket) => {
      socket.on('error', () => {});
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
          const respond = () => {
            if (socket.destroyed || !socket.writable) return;
            const respObj = {
              protocol_version: 1,
              request_id: req.request_id,
              session_id: req.session_id ?? 'ws-sess',
              status: 'ok',
              elapsed_ms: 0,
              data: { kind: 'ack', payload: cmdType === 'poll_binding_call' ? null : {} },
            };
            const body = Buffer.from(JSON.stringify(respObj), 'utf8');
            const hdr = Buffer.alloc(4);
            hdr.writeUInt32LE(body.length, 0);
            socket.write(Buffer.concat([hdr, body]));
          };
          if (cmdType === 'context_add_init_script') {
            setTimeout(() => {
              initScriptCompleted = true;
              respond();
            }, 35);
          } else if (cmdType === 'poll_binding_call') {
            setTimeout(respond, 20);
          } else {
            respond();
          }
        }
      });
    });
    await new Promise<void>((resolve) => server.listen(sockPath, resolve));
    const client = new DaemonSocketClient(sockPath);
    const page = new PageImpl(client, sockPath, 'ws-sess', { ownsClient: false, isPrimary: true });
    const ctx = new BrowserContextImpl(page);
    try {
      const seen: string[] = [];
      const resolvedBeforeInit: boolean[] = [];
      const p1 = page
        .routeWebSocket(/\/ws1/, () => {
          seen.push('ws1');
        })
        .then(() => {
          resolvedBeforeInit.push(!initScriptCompleted);
        });
      const p2 = page
        .routeWebSocket(/\/ws2/, () => {
          seen.push('ws2');
        })
        .then(() => {
          resolvedBeforeInit.push(!initScriptCompleted);
        });
      await Promise.all([p1, p2]);

      // Neither concurrent caller resolved before `context_add_init_script` finished.
      assert.deepEqual(resolvedBeforeInit, [false, false]);
      // Binding + page init script were each installed exactly once.
      assert.equal(commands.filter((c) => c.type === 'expose_binding').length, 1);
      assert.equal(commands.filter((c) => c.type === 'context_add_init_script').length, 1);

      // Both handlers MUST be registered on the single shared WsRouteManager!
      const manager = (page as unknown as { wsRouteManager: { handleBridgeCall: (a: string, p: Record<string, unknown>) => Promise<unknown> } }).wsRouteManager;
      assert.ok(manager, 'wsRouteManager must be initialized');
      const r1 = (await manager.handleBridgeCall('open', { id: 'c1', url: 'wss://example.test/ws1' })) as { matched?: boolean };
      const r2 = (await manager.handleBridgeCall('open', { id: 'c2', url: 'wss://example.test/ws2' })) as { matched?: boolean };
      assert.equal(r1.matched, true);
      assert.equal(r2.matched, true);
      assert.deepEqual(seen.sort(), ['ws1', 'ws2']);

      // Concurrent context.routeWebSocket also deduplicates context-level init script.
      const beforeCtxInit = commands.filter((c) => c.type === 'context_add_init_script').length;
      await Promise.all([
        ctx.routeWebSocket(/\/cws1/, () => {}),
        ctx.routeWebSocket(/\/cws2/, () => {}),
      ]);
      const afterCtxInit = commands.filter((c) => c.type === 'context_add_init_script').length;
      assert.equal(afterCtxInit - beforeCtxInit, 1);

      // Concurrent ClockImpl calls deduplicate lazy CLOCK_SOURCE installation.
      let clockInitScripts = 0;
      const clock = new ClockImpl({
        addInitScript: async (script: string) => {
          if (script.includes('__prClock = module.exports.inject')) {
            clockInitScripts++;
            await new Promise((r) => setTimeout(r, 20));
          }
        },
        pages: () => [{ evaluate: async () => undefined }],
        browserName: () => 'chromium',
      });
      await Promise.all([clock.setFixedTime(1000), clock.pauseAt(2000)]);
      assert.equal(clockInitScripts, 1);
    } finally {
      await ctx.close().catch(() => undefined);
      client.close();
      server.close();
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });
});
