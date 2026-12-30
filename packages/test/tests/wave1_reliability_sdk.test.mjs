import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { spawn, spawnSync } from 'node:child_process';
import { fileURLToPath, pathToFileURL } from 'node:url';

import { errors, TimeoutError } from '../src/index.ts';
import { PageImpl } from '../src/page.ts';
import { BrowserContextImpl } from '../src/browserContext.ts';
import { WorkerImpl } from '../src/pageObjects.ts';
import { createHandleFromDescriptor, waitForSelectorOnHost } from '../src/handles.ts';
import { createStandaloneRequestContext } from '../src/apiRequest.ts';
import { makeRequest } from '../src/networkTypes.ts';
import { getTestIdAttribute, getTestIdAttributeSeq, selectors } from '../src/selectors.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const pkgRoot = path.resolve(__dirname, '..');
const repoRoot = path.resolve(pkgRoot, '../..');
const distIndexUrl = pathToFileURL(path.join(pkgRoot, 'dist/index.js')).href;
const distWorkerPath = path.join(pkgRoot, 'dist/worker.js');

function makeStubClient(handler) {
  return {
    send: async (sessionId, action, params, opts) => {
      if (handler) return await handler(sessionId, action, params, opts);
      return { ok: true, data: { payload: null } };
    },
    setSessionSlowMo: () => {},
    setSessionHook: () => {},
    close: () => {},
  };
}

function makeTempDir(prefix) {
  return fs.mkdtempSync(path.join(os.tmpdir(), prefix));
}

function makeDummySocketServer(sockPath) {
  const sockets = new Set();
  const server = net.createServer((socket) => {
    sockets.add(socket);
    socket.on('close', () => sockets.delete(socket));
    socket.on('error', () => {});
  });
  server.destroyAll = () => {
    for (const s of sockets) s.destroy();
  };
  return new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(sockPath, () => resolve(server));
  });
}

function parseWorkerEvents(stdout) {
  const events = [];
  for (const line of stdout.split(/\r?\n/)) {
    if (!line.startsWith('__PR_EVENT__:')) continue;
    events.push(JSON.parse(line.slice('__PR_EVENT__:'.length)));
  }
  return events;
}

function runWorkerJob(job, timeoutMs = 10_000) {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, [distWorkerPath], {
      env: {
        ...process.env,
        PLAYRIGHT_WORKER_JOB: JSON.stringify(job),
      },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let stdout = '';
    let stderr = '';
    const timer = setTimeout(() => {
      child.kill('SIGKILL');
      reject(new Error(`runWorkerJob timed out after ${timeoutMs}ms\nstdout=${stdout}\nstderr=${stderr}`));
    }, timeoutMs);
    child.stdout.on('data', (chunk) => {
      stdout += chunk.toString('utf8');
    });
    child.stderr.on('data', (chunk) => {
      stderr += chunk.toString('utf8');
    });
    child.on('error', (err) => {
      clearTimeout(timer);
      reject(err);
    });
    child.on('close', (code) => {
      clearTimeout(timer);
      resolve({ code, stdout, stderr, events: parseWorkerEvents(stdout) });
    });
  });
}

function assertIsTimeoutError(err, label) {
  assert.ok(err instanceof errors.TimeoutError, `${label}: expected instanceof errors.TimeoutError, got ${err?.constructor?.name}: ${err?.message}`);
  assert.ok(err instanceof TimeoutError, `${label}: expected instanceof TimeoutError`);
  assert.equal(err.name, 'TimeoutError', `${label}: expected err.name === 'TimeoutError'`);
}

// ---------------------------------------------------------------------------
// Fix 1: TimeoutError consistency across Playwright-surface timeout sites
// ---------------------------------------------------------------------------

test('Fix 1: waitForURL and waitForNavigation (with and without url) throw TimeoutError', async () => {
  const client = makeStubClient(async (_sid, action, params) => {
    if (action === 'locator_query' && params?.query?.query === 'page_url') {
      return { ok: true, data: { payload: 'http://example.test/start' } };
    }
    return { ok: true, data: { payload: null } };
  });
  const page = new PageImpl(client, '/tmp/unused.sock', 'sess-timeout-1', {
    actionTimeout: 100,
    navigationTimeout: 100,
  });

  await assert.rejects(
    () => page.waitForURL('**/never-reached', { timeout: 60 }),
    (err) => {
      assertIsTimeoutError(err, 'page.waitForURL');
      return true;
    }
  );

  await assert.rejects(
    () => page.waitForNavigation({ timeout: 60 }),
    (err) => {
      assertIsTimeoutError(err, 'page.waitForNavigation (no url)');
      return true;
    }
  );

  await assert.rejects(
    () => page.waitForNavigation({ url: '**/never-reached', timeout: 60 }),
    (err) => {
      assertIsTimeoutError(err, 'page.waitForNavigation (with url)');
      return true;
    }
  );

  page.markClosed();
});

test('Fix 1: waitForSelector (page, frame, elementHandle) and waitForElementState throw TimeoutError', async () => {
  const client = makeStubClient(async (_sid, action, params) => {
    if (action === 'locator_query') {
      const q = params?.query?.query;
      if (q === 'is_visible' || q === 'is_hidden' || q === 'is_enabled' || q === 'is_editable') {
        return { ok: true, data: { payload: false } };
      }
      if (q === 'eval_handle' || q === 'handle_call') {
        return {
          ok: true,
          data: {
            payload: {
              handle_id: null,
              is_element: false,
              js_type: 'object',
              subtype: 'null',
              preview: 'null',
              value: null,
            },
          },
        };
      }
    }
    return { ok: true, data: { payload: null } };
  });

  const page = new PageImpl(client, '/tmp/unused.sock', 'sess-timeout-2', {
    actionTimeout: 100,
  });

  await assert.rejects(
    () => page.waitForSelector('#does-not-exist', { timeout: 60 }),
    (err) => {
      assertIsTimeoutError(err, 'page.waitForSelector');
      return true;
    }
  );

  await assert.rejects(
    () => page.mainFrame().waitForSelector('#does-not-exist', { timeout: 60 }),
    (err) => {
      assertIsTimeoutError(err, 'frame.waitForSelector');
      return true;
    }
  );

  const stubHost = {
    client,
    sessionId: 'sess-timeout-2',
    defaultTimeout: () => 60,
    resolveContentFrame: async () => null,
    resolveFrameById: () => null,
  };
  const el = createHandleFromDescriptor(stubHost, {
    handle_id: 'h-1',
    is_element: true,
    js_type: 'object',
    preview: '<div>',
  }).asElement();
  assert.ok(el, 'expected ElementHandle');
  // Override isVisible on the handle so waitForElementState polls cleanly to timeout.
  el.isVisible = async () => false;

  await assert.rejects(
    () => el.waitForSelector('#child-missing', { timeout: 60 }),
    (err) => {
      assertIsTimeoutError(err, 'elementHandle.waitForSelector');
      return true;
    }
  );

  await assert.rejects(
    () => waitForSelectorOnHost(stubHost, '#host-missing', { timeout: 60 }),
    (err) => {
      assertIsTimeoutError(err, 'waitForSelectorOnHost');
      return true;
    }
  );

  await assert.rejects(
    () => el.waitForElementState('visible', { timeout: 60 }),
    (err) => {
      assertIsTimeoutError(err, 'elementHandle.waitForElementState');
      return true;
    }
  );

  page.markClosed();
});

test('Fix 1: APIRequestContext.get against stalled local HTTP server throws TimeoutError (src + dist)', async () => {
  const openSockets = new Set();
  const server = http.createServer((_req, _res) => {
    // Intentionally stall without writing response headers.
  });
  server.on('connection', (sock) => {
    openSockets.add(sock);
    sock.on('close', () => openSockets.delete(sock));
  });

  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address();
  const url = `http://127.0.0.1:${port}/stall`;

  try {
    const reqCtx = await createStandaloneRequestContext();
    await assert.rejects(
      () => reqCtx.get(url, { timeout: 80 }),
      (err) => {
        assertIsTimeoutError(err, 'src APIRequestContext.get');
        return true;
      }
    );
    await reqCtx.dispose();

    // Also verify against the built dist/index.js export surface.
    const distSdk = await import(distIndexUrl);
    const distCtx = await distSdk.request.newContext();
    await assert.rejects(
      () => distCtx.get(url, { timeout: 80 }),
      (err) => {
        assert.ok(
          err instanceof distSdk.errors.TimeoutError,
          `dist APIRequestContext.get: expected instanceof dist errors.TimeoutError, got ${err?.constructor?.name}`
        );
        assert.equal(err.name, 'TimeoutError');
        return true;
      }
    );
    await distCtx.dispose();
  } finally {
    for (const sock of openSockets) sock.destroy();
    await new Promise((resolve) => server.close(resolve));
  }
});

// ---------------------------------------------------------------------------
// Fix 2: Isolate top-level selectors.setTestIdAttribute() across specs & jobs
// ---------------------------------------------------------------------------

test('Fix 2: selectors.getTestIdAttributeSeq increments monotonically', () => {
  const prev = getTestIdAttribute();
  try {
    const seq0 = getTestIdAttributeSeq();
    selectors.setTestIdAttribute('data-seq-a');
    const seq1 = getTestIdAttributeSeq();
    assert.equal(getTestIdAttribute(), 'data-seq-a');
    assert.ok(seq1 > seq0);

    // Even setting the same value increments the write counter.
    selectors.setTestIdAttribute('data-seq-a');
    const seq2 = getTestIdAttributeSeq();
    assert.ok(seq2 > seq1);

    // Invalid input throws without incrementing.
    assert.throws(() => selectors.setTestIdAttribute('   '));
    assert.equal(getTestIdAttributeSeq(), seq2);
  } finally {
    selectors.setTestIdAttribute(prev);
  }
});

test('Fix 2: top-level selectors.setTestIdAttribute isolation across multi-file, dual-setter, throwing import, test.use, collectOnly, and persistent worker jobs', async () => {
  const tmpDir = makeTempDir('playright-wave1-testid-');
  const resultsDir = path.join(tmpDir, 'results');
  fs.mkdirSync(resultsDir, { recursive: true });
  const sockPath = path.join(tmpDir, 'dummy.sock');
  const server = await makeDummySocketServer(sockPath);

  const readAttrExpr = `(globalThis[Symbol.for('playright.testIdAttribute')] || 'data-testid')`;
  const writeSpec = (name, body) => {
    const full = path.join(tmpDir, name);
    fs.writeFileSync(full, body, 'utf8');
    return full;
  };

  try {
    // 1. Single setter [a, b]: a sets 'data-qa', b must still see default 'data-testid'.
    const specA = writeSpec(
      'a_setter.spec.mjs',
      `import { test, expect, selectors } from ${JSON.stringify(distIndexUrl)};
selectors.setTestIdAttribute('data-qa');
test('a sees data-qa', async () => {
  expect(${readAttrExpr}).toBe('data-qa');
});
`
    );
    const specB = writeSpec(
      'b_clean.spec.mjs',
      `import { test, expect } from ${JSON.stringify(distIndexUrl)};
test('b sees default data-testid', async () => {
  expect(${readAttrExpr}).toBe('data-testid');
});
`
    );
    const run1 = await runWorkerJob({
      socketPath: sockPath,
      specFiles: [specA, specB],
      updateSnapshots: false,
      resultsDir,
    });
    assert.equal(run1.code, 0, `single-setter job failed: ${run1.stderr}\n${run1.stdout}`);
    const run1Results = run1.events.filter((e) => e.type === 'test_result');
    assert.equal(run1Results.length, 2);
    assert.ok(run1Results.every((r) => r.status === 'passed'), JSON.stringify(run1Results));

    // 2. Dual conflicting setters [dualA, dualB]: each must see its own top-level attribute.
    const dualA = writeSpec(
      'dual_a.spec.mjs',
      `import { test, expect, selectors } from ${JSON.stringify(distIndexUrl)};
selectors.setTestIdAttribute('data-dual-a');
test('dualA sees data-dual-a', async () => {
  expect(${readAttrExpr}).toBe('data-dual-a');
});
`
    );
    const dualB = writeSpec(
      'dual_b.spec.mjs',
      `import { test, expect, selectors } from ${JSON.stringify(distIndexUrl)};
selectors.setTestIdAttribute('data-dual-b');
test('dualB sees data-dual-b', async () => {
  expect(${readAttrExpr}).toBe('data-dual-b');
});
`
    );
    const run2 = await runWorkerJob({
      socketPath: sockPath,
      specFiles: [dualA, dualB],
      updateSnapshots: false,
      resultsDir,
    });
    assert.equal(run2.code, 0, `dual-setter job failed: ${run2.stderr}`);
    const run2Results = run2.events.filter((e) => e.type === 'test_result');
    assert.equal(run2Results.length, 2);
    assert.ok(run2Results.every((r) => r.status === 'passed'), JSON.stringify(run2Results));

    // 3. Throwing import after setting attribute must restore baseline before subsequent spec.
    const throwingSpec = writeSpec(
      'throwing_setter.spec.mjs',
      `import { selectors } from ${JSON.stringify(distIndexUrl)};
selectors.setTestIdAttribute('data-leaked-from-throw');
throw new Error('boom during module eval');
`
    );
    const run3 = await runWorkerJob({
      socketPath: sockPath,
      specFiles: [throwingSpec, specB],
      updateSnapshots: false,
      resultsDir,
    });
    const run3Results = run3.events.filter((e) => e.type === 'test_result');
    assert.equal(run3Results.length, 2);
    assert.equal(run3Results[0].status, 'failed');
    assert.equal(run3Results[1].status, 'passed', JSON.stringify(run3Results));

    // 4. Precedence: projectUse < top-level selectors.setTestIdAttribute < describe test.use,
    //    including explicit top-level reset back to 'data-testid' over projectUse.
    const overrideSpec = writeSpec(
      'override.spec.mjs',
      `import { test, expect, selectors } from ${JSON.stringify(distIndexUrl)};
selectors.setTestIdAttribute('data-top-level');
test('outside describe sees top-level', async () => {
  expect(${readAttrExpr}).toBe('data-top-level');
});
test.describe('scoped', () => {
  test.use({ testIdAttribute: 'data-describe-use' });
  test('inside describe sees test.use', async () => {
    expect(${readAttrExpr}).toBe('data-describe-use');
  });
});
`
    );
    const explicitDefaultSpec = writeSpec(
      'explicit_default.spec.mjs',
      `import { test, expect, selectors } from ${JSON.stringify(distIndexUrl)};
selectors.setTestIdAttribute('data-testid');
test('explicit default overrides projectUse', async () => {
  expect(${readAttrExpr}).toBe('data-testid');
});
`
    );
    const projectSpec = writeSpec(
      'project_default.spec.mjs',
      `import { test, expect } from ${JSON.stringify(distIndexUrl)};
test('inherits projectUse without top-level setter', async () => {
  expect(${readAttrExpr}).toBe('data-project');
});
`
    );
    const run4 = await runWorkerJob({
      socketPath: sockPath,
      specFiles: [overrideSpec, explicitDefaultSpec, projectSpec],
      projectUse: { testIdAttribute: 'data-project' },
      updateSnapshots: false,
      resultsDir,
    });
    assert.equal(run4.code, 0, `override job failed: ${run4.stderr}`);
    const run4Results = run4.events.filter((e) => e.type === 'test_result');
    assert.equal(run4Results.length, 4);
    assert.ok(run4Results.every((r) => r.status === 'passed'), JSON.stringify(run4Results));

    // 5. collectOnly mode does not leak top-level attribute across imported specs.
    const collectCheckSpec = writeSpec(
      'collect_check.spec.mjs',
      `import { test } from ${JSON.stringify(distIndexUrl)};
if (${readAttrExpr} !== 'data-testid') {
  throw new Error('collectOnly leaked testIdAttribute: ' + ${readAttrExpr});
}
test('collected ok', async () => {});
`
    );
    const collectRun = await runWorkerJob({
      socketPath: sockPath,
      specFiles: [specA, collectCheckSpec],
      collectOnly: true,
      listOnly: true,
      updateSnapshots: false,
      resultsDir,
    });
    assert.equal(collectRun.code, 0, `collectOnly failed: ${collectRun.stderr}\n${collectRun.stdout}`);

    // 6. Persistent worker mode: Job 1 sets top-level attribute, Job 2 sees clean baseline.
    const persistentChild = spawn(process.execPath, [distWorkerPath], {
      env: {
        ...process.env,
        PLAYRIGHT_WORKER_PERSISTENT: '1',
      },
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    let pStdout = '';
    let pStderr = '';
    const jobDoneQueue = [];
    let pendingJobDone = null;
    persistentChild.stdout.on('data', (chunk) => {
      const text = chunk.toString('utf8');
      pStdout += text;
      for (const line of text.split(/\r?\n/)) {
        if (!line.startsWith('__PR_EVENT__:')) continue;
        const ev = JSON.parse(line.slice('__PR_EVENT__:'.length));
        if (ev.type === 'job_done') {
          if (pendingJobDone) {
            const r = pendingJobDone;
            pendingJobDone = null;
            r(ev);
          } else {
            jobDoneQueue.push(ev);
          }
        }
      }
    });
    persistentChild.stderr.on('data', (chunk) => {
      pStderr += chunk.toString('utf8');
    });
    const nextJobDone = () =>
      jobDoneQueue.length > 0
        ? Promise.resolve(jobDoneQueue.shift())
        : new Promise((resolve, reject) => {
            const timer = setTimeout(() => {
              persistentChild.kill('SIGKILL');
              reject(new Error(`persistent worker timed out\nstdout=${pStdout}\nstderr=${pStderr}`));
            }, 10_000);
            pendingJobDone = (ev) => {
              clearTimeout(timer);
              resolve(ev);
            };
          });

    persistentChild.stdin.write(
      `${JSON.stringify({
        type: 'run',
        job: {
          socketPath: sockPath,
          specFiles: [specA],
          updateSnapshots: false,
          resultsDir,
        },
      })}\n`
    );
    const done1 = await nextJobDone();
    assert.equal(done1.ok, true, pStderr);
    assert.equal(done1.had_failure, false, pStdout);

    persistentChild.stdin.write(
      `${JSON.stringify({
        type: 'run',
        job: {
          socketPath: sockPath,
          specFiles: [specB],
          updateSnapshots: false,
          resultsDir,
        },
      })}\n`
    );
    const done2 = await nextJobDone();
    assert.equal(done2.ok, true, pStderr);
    assert.equal(done2.had_failure, false, `Persistent worker leaked testIdAttribute:\n${pStdout}`);

    persistentChild.stdin.write(`${JSON.stringify({ type: 'shutdown' })}\n`);
    persistentChild.stdin.end();
    const exitCode = await new Promise((resolve) => persistentChild.on('close', resolve));
    assert.equal(exitCode, 0, pStderr);
  } finally {
    server.destroyAll();
    await new Promise((resolve) => server.close(resolve));
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

// ---------------------------------------------------------------------------
// Fix 3: waitForEvent() fail-fast on already-closed targets + close payload
// ---------------------------------------------------------------------------

test('Fix 3: PageImpl waitForEvent/waitForResponse/waitForRequest fail-fast and close payload parity', async () => {
  const client = makeStubClient(async (_sid, action) => {
    if (action === 'get_network') return { ok: true, data: { payload: [] } };
    return { ok: true, data: { payload: null } };
  });

  // 1. Live page.waitForEvent('close') resolves to page on markClosed() and close(),
  //    and markClosed() cancels pending non-'close' waiters before emitting 'close'.
  const livePage1 = new PageImpl(client, '/tmp/unused.sock', 'sess-close-1', {});
  const pendingNonClose = livePage1.waitForEvent('console', { timeout: 5000 });
  const pendingCloseFalsy = livePage1.waitForEvent('close', {
    predicate: () => false,
    timeout: 5000,
  });
  const closeP1 = livePage1.waitForEvent('close', { timeout: 5000 });
  let consoleListenersDuringClose = -1;
  livePage1.on('close', () => {
    consoleListenersDuringClose = livePage1.listenerCount('console');
  });
  assert.equal(livePage1.listenerCount('console'), 1);
  const tMarkClose = Date.now();
  livePage1.markClosed();
  assert.equal(
    consoleListenersDuringClose,
    0,
    'markClosed() must cancel non-close waitForEvent waiters before emitting close'
  );
  assert.equal(await closeP1, livePage1);
  await assert.rejects(() => pendingNonClose, /Target page, context or browser has been closed/);
  await assert.rejects(() => pendingCloseFalsy, /Target page, context or browser has been closed/);
  assert.ok(Date.now() - tMarkClose < 200, 'markClosed() must cancel pending waiters promptly');

  const livePage2 = new PageImpl(client, '/tmp/unused.sock', 'sess-close-2', {});
  const closeP2 = livePage2.waitForEvent('close', { timeout: 5000 });
  await livePage2.close();
  assert.equal(await closeP2, livePage2);

  // 2. Already-closed PageImpl rejects non-close events in < 200ms (even with timeout: 5000)
  for (const ev of ['console', 'filechooser', 'dialog', 'popup', 'request', 'response']) {
    const t0 = Date.now();
    await assert.rejects(
      () => livePage1.waitForEvent(ev, { timeout: 5000 }),
      /Target page, context or browser has been closed/
    );
    assert.ok(Date.now() - t0 < 200, `already-closed page.waitForEvent('${ev}') took too long`);
  }

  // 3. Already-closed waitForResponse / waitForRequest fail-fast in < 200ms
  {
    const t0 = Date.now();
    await assert.rejects(
      () => livePage1.waitForResponse(() => true, { timeout: 5000 }),
      /Target page, context or browser has been closed/
    );
    assert.ok(Date.now() - t0 < 200);
  }
  {
    const t0 = Date.now();
    await assert.rejects(
      () => livePage1.waitForRequest(() => true, { timeout: 5000 }),
      /Target page, context or browser has been closed/
    );
    assert.ok(Date.now() - t0 < 200);
  }

  // 4. Mid-wait close in waitForResponse / waitForRequest throws closed error (not TimeoutError)
  {
    const closingPage = new PageImpl(client, '/tmp/unused.sock', 'sess-midclose-1', {});
    setTimeout(() => closingPage.markClosed(), 20);
    await assert.rejects(
      () => closingPage.waitForResponse(() => false, { timeout: 5000 }),
      (err) => {
        assert.ok(!(err instanceof TimeoutError), 'expected closed error, not TimeoutError');
        assert.match(err.message, /Target page, context or browser has been closed/);
        return true;
      }
    );
  }
  {
    const closingPage = new PageImpl(client, '/tmp/unused.sock', 'sess-midclose-2', {});
    setTimeout(() => closingPage.markClosed(), 20);
    await assert.rejects(
      () => closingPage.waitForRequest(() => false, { timeout: 5000 }),
      (err) => {
        assert.ok(!(err instanceof TimeoutError), 'expected closed error, not TimeoutError');
        assert.match(err.message, /Target page, context or browser has been closed/);
        return true;
      }
    );
  }

  // 5. Already-closed page.waitForEvent('close') with no predicate, sync/async truthy, falsy, and throwing predicates
  assert.equal(await livePage1.waitForEvent('close', { timeout: 5000 }), livePage1);
  assert.equal(
    await livePage1.waitForEvent('close', { predicate: (p) => p === livePage1, timeout: 5000 }),
    livePage1
  );
  assert.equal(
    await livePage1.waitForEvent('close', async (p) => {
      await new Promise((r) => setTimeout(r, 5));
      return p === livePage1;
    }),
    livePage1
  );
  await assert.rejects(
    () => livePage1.waitForEvent('close', { predicate: () => false, timeout: 5000 }),
    /Target page, context or browser has been closed/
  );
  await assert.rejects(
    () =>
      livePage1.waitForEvent('close', async () => {
        throw new Error('custom-page-predicate-boom');
      }),
    /custom-page-predicate-boom/
  );

  // 6. Open page whose owning context is already closed fails fast on waitForEvent/waitForResponse/waitForRequest
  const ctxClosedPage = new PageImpl(client, '/tmp/unused.sock', 'sess-ctx-closed-race', {});
  ctxClosedPage.setBrowserContext({ isClosed: () => true, unregisterPage: () => {} });
  {
    const t0 = Date.now();
    await assert.rejects(
      () => ctxClosedPage.waitForEvent('console', { timeout: 5000 }),
      /Target page, context or browser has been closed/
    );
    await assert.rejects(
      () => ctxClosedPage.waitForResponse(() => true, { timeout: 5000 }),
      /Target page, context or browser has been closed/
    );
    await assert.rejects(
      () => ctxClosedPage.waitForRequest(() => true, { timeout: 5000 }),
      /Target page, context or browser has been closed/
    );
    assert.equal(await ctxClosedPage.waitForEvent('close', { timeout: 5000 }), ctxClosedPage);
    assert.ok(Date.now() - t0 < 200);
  }
  ctxClosedPage.markClosed();
});

test('Fix 3: BrowserContextImpl and WorkerImpl waitForEvent fail-fast + close predicates', async () => {
  const client = makeStubClient();
  const primaryPage = new PageImpl(client, '/tmp/unused.sock', 'sess-ctx-close', {});
  const ctx = new BrowserContextImpl(primaryPage, {});

  // Live context.waitForEvent('close') resolves to ctx
  const liveCtxClose = ctx.waitForEvent('close', { timeout: 5000 });
  await ctx.close();
  assert.equal(await liveCtxClose, ctx);

  // Already-closed BrowserContextImpl rejects non-close events in < 200ms
  const t0 = Date.now();
  await assert.rejects(
    () => ctx.waitForEvent('page', { timeout: 5000 }),
    /Target page, context or browser has been closed/
  );
  assert.ok(Date.now() - t0 < 200);

  // Already-closed context.waitForEvent('close') predicate matrix
  assert.equal(await ctx.waitForEvent('close', { timeout: 5000 }), ctx);
  assert.equal(
    await ctx.waitForEvent('close', (c) => c === ctx),
    ctx
  );
  assert.equal(
    await ctx.waitForEvent('close', {
      predicate: async (c) => c === ctx,
      timeout: 5000,
    }),
    ctx
  );
  await assert.rejects(
    () => ctx.waitForEvent('close', { predicate: () => false, timeout: 5000 }),
    /Target page, context or browser has been closed/
  );
  await assert.rejects(
    () =>
      ctx.waitForEvent('close', () => {
        throw new Error('custom-ctx-predicate-boom');
      }),
    /custom-ctx-predicate-boom/
  );

  // WorkerImpl: active in-flight non-close waiter cancelled on markClosed(), close resolves to worker,
  // and emitter listeners are cleared after close.
  const w1 = new WorkerImpl(client, 'sess-w1', 'worker-1', 'http://example.test/w.js', () => 5000);
  let w1CloseCount = 0;
  w1.on('close', () => {
    w1CloseCount += 1;
  });
  w1.on('message', () => {});
  const w1NonClose = w1.waitForEvent('message', { timeout: 5000 });
  const w1Close = w1.waitForEvent('close', { timeout: 5000 });
  const w1CloseFalsy = w1.waitForEvent('close', { predicate: () => false, timeout: 5000 });
  w1.markClosed();
  assert.equal(w1CloseCount, 1);
  assert.equal(await w1Close, w1);
  await assert.rejects(() => w1NonClose, /Target page, context or browser has been closed/);
  await assert.rejects(() => w1CloseFalsy, /Target page, context or browser has been closed/);
  assert.equal(w1.hasCloseListeners(), false);
  assert.deepEqual(w1.emitter.eventNames(), []);

  // Already-closed WorkerImpl fail-fast and predicate matrix
  const tw = Date.now();
  await assert.rejects(
    () => w1.waitForEvent('message', { timeout: 5000 }),
    /Target page, context or browser has been closed/
  );
  assert.ok(Date.now() - tw < 200);
  assert.equal(await w1.waitForEvent('close', { timeout: 5000 }), w1);
  assert.equal(await w1.waitForEvent('close', (w) => w === w1), w1);
  assert.equal(await w1.waitForEvent('close', async (w) => w === w1), w1);
  await assert.rejects(
    () => w1.waitForEvent('close', { predicate: () => false, timeout: 5000 }),
    /Target page, context or browser has been closed/
  );
  await assert.rejects(
    () =>
      w1.waitForEvent('close', () => {
        throw new Error('custom-worker-predicate-boom');
      }),
    /custom-worker-predicate-boom/
  );
});

// ---------------------------------------------------------------------------
// Fix 4: SDK polling when request_headers_complete === false
// ---------------------------------------------------------------------------

test('Fix 4: networkTypes._updateFromEvent does not latch headersSettled when request_headers_complete === false', async () => {
  let refreshCalls = 0;
  const req = makeRequest({
    url: () => 'http://example.test/api',
    method: () => 'GET',
    headers: () => ({ accept: '*/*' }),
    postData: () => null,
    resourceType: () => 'fetch',
    refreshHeaders: async () => {
      refreshCalls += 1;
      return { accept: '*/*', cookie: 'sid=complete-123' };
    },
  });

  req._updateFromEvent({
    type: 'http_request',
    url: 'http://example.test/api',
    method: 'GET',
    request_headers: { accept: '*/*' },
    request_headers_complete: false,
  });

  const all = await req.allHeaders();
  assert.equal(refreshCalls, 1, 'allHeaders() must still call refreshHeaders when incomplete');
  assert.equal(all.cookie, 'sid=complete-123');

  // Subsequent incomplete event must not clobber already-settled headers.
  req._updateFromEvent({
    type: 'http_request',
    url: 'http://example.test/api',
    method: 'GET',
    request_headers: { accept: 'stale' },
    request_headers_complete: false,
  });
  assert.equal((await req.allHeaders()).cookie, 'sid=complete-123');
});

test('Fix 4: pollTerminalNetworkHeaders waits while request_headers_complete === false and resolves once complete', async () => {
  let polls = 0;
  const client = makeStubClient(async (_sid, action) => {
    if (action === 'get_network') {
      polls += 1;
      if (polls < 3) {
        return {
          ok: true,
          data: {
            payload: [
              {
                seq: 10,
                kind: {
                  type: 'http_request',
                  request_id: 'req-42',
                  url: 'http://example.test/data',
                  method: 'GET',
                  status: 200,
                  request_headers: { accept: '*/*' },
                  request_headers_complete: false,
                },
              },
            ],
          },
        };
      }
      return {
        ok: true,
        data: {
          payload: [
            {
              seq: 10,
              kind: {
                type: 'http_request',
                request_id: 'req-42',
                url: 'http://example.test/data',
                method: 'GET',
                status: 200,
                request_headers: { accept: '*/*', cookie: 'session=warm-daemon-ok' },
                request_headers_complete: true,
              },
            },
          ],
        },
      };
    }
    return { ok: true, data: { payload: null } };
  });

  const page = new PageImpl(client, '/tmp/unused.sock', 'sess-hdr-poll', {});
  const headers = await page.pollTerminalNetworkHeaders({
    requestId: 'req-42',
    url: 'http://example.test/data',
    method: 'GET',
    field: 'request_headers',
    maxWaitMs: 400,
  });

  assert.ok(polls >= 3, `expected at least 3 polls before completion, got ${polls}`);
  assert.equal(headers?.cookie, 'session=warm-daemon-ok');

  // Fallback check: if request_headers_complete stays false until deadline, return fallback headers.
  let fallbackPolls = 0;
  const stalledClient = makeStubClient(async (_sid, action) => {
    if (action === 'get_network') {
      fallbackPolls += 1;
      return {
        ok: true,
        data: {
          payload: [
            {
              seq: 11,
              kind: {
                type: 'http_request',
                request_id: 'req-43',
                url: 'http://example.test/fallback',
                method: 'GET',
                status: 200,
                request_headers: { accept: 'application/json' },
                request_headers_complete: false,
              },
            },
          ],
        },
      };
    }
    return { ok: true, data: { payload: null } };
  });
  const stalledPage = new PageImpl(stalledClient, '/tmp/unused.sock', 'sess-hdr-fallback', {});
  const fallback = await stalledPage.pollTerminalNetworkHeaders({
    requestId: 'req-43',
    url: 'http://example.test/fallback',
    method: 'GET',
    field: 'request_headers',
    maxWaitMs: 50,
  });
  assert.ok(fallbackPolls >= 2);
  assert.deepEqual(fallback, { accept: 'application/json' });

  page.markClosed();
  stalledPage.markClosed();
});

test('Fix 4 (security): pollTerminalNetworkHeaders without requestId never leaks older request cookies into a newer incomplete request', async () => {
  // Case 1: Request A (older, same URL+method, complete with cookie=user=A) and
  // Request B (newer, same URL+method, incomplete initially then completes with cookie=user=B).
  // Also inject a third Request C (cookie=user=C) on poll 3 to prove targetRequestId pinned to req-B.
  let polls = 0;
  const client = makeStubClient(async (_sid, action) => {
    if (action === 'get_network') {
      polls += 1;
      const reqA = {
        seq: 100,
        kind: {
          type: 'http_request',
          request_id: 'req-A',
          url: 'http://example.test/profile',
          method: 'GET',
          status: 200,
          request_headers: { accept: '*/*', cookie: 'user=A' },
          request_headers_complete: true,
        },
      };
      if (polls < 3) {
        return {
          ok: true,
          data: {
            payload: [
              reqA,
              {
                seq: 101,
                kind: {
                  type: 'http_request',
                  request_id: 'req-B',
                  url: 'http://example.test/profile',
                  method: 'GET',
                  status: 200,
                  request_headers: { accept: '*/*' },
                  request_headers_complete: false,
                },
              },
            ],
          },
        };
      }
      return {
        ok: true,
        data: {
          payload: [
            reqA,
            {
              seq: 101,
              kind: {
                type: 'http_request',
                request_id: 'req-B',
                url: 'http://example.test/profile',
                method: 'GET',
                status: 200,
                request_headers: { accept: '*/*', cookie: 'user=B' },
                request_headers_complete: true,
              },
            },
            {
              seq: 102,
              kind: {
                type: 'http_request',
                request_id: 'req-C',
                url: 'http://example.test/profile',
                method: 'GET',
                status: 200,
                request_headers: { accept: '*/*', cookie: 'user=C' },
                request_headers_complete: true,
              },
            },
          ],
        },
      };
    }
    return { ok: true, data: { payload: null } };
  });

  const page = new PageImpl(client, '/tmp/unused.sock', 'sess-hdr-isolation', {});
  const headers = await page.pollTerminalNetworkHeaders({
    url: 'http://example.test/profile',
    method: 'GET',
    field: 'request_headers',
    maxWaitMs: 400,
  });
  assert.ok(polls >= 3, `expected polling until req-B completes, got ${polls}`);
  assert.notEqual(headers?.cookie, 'user=A', 'must never leak Request A cookie into Request B');
  assert.equal(headers?.cookie, 'user=B', 'must pin to Request B and return Request B cookie');

  // Case 2: Request B never completes before deadline — must return Request B fallback, never Request A's cookie.
  let fallbackPolls = 0;
  const fallbackClient = makeStubClient(async (_sid, action) => {
    if (action === 'get_network') {
      fallbackPolls += 1;
      return {
        ok: true,
        data: {
          payload: [
            {
              seq: 200,
              kind: {
                type: 'http_request',
                request_id: 'req-A2',
                url: 'http://example.test/profile',
                method: 'GET',
                status: 200,
                request_headers: { accept: '*/*', cookie: 'user=A' },
                request_headers_complete: true,
              },
            },
            {
              seq: 201,
              kind: {
                type: 'http_request',
                request_id: 'req-B2',
                url: 'http://example.test/profile',
                method: 'GET',
                status: 200,
                request_headers: { accept: 'application/json', 'x-request': 'B' },
                request_headers_complete: false,
              },
            },
          ],
        },
      };
    }
    return { ok: true, data: { payload: null } };
  });
  const fallbackPage = new PageImpl(fallbackClient, '/tmp/unused.sock', 'sess-hdr-iso-fallback', {});
  const fallback = await fallbackPage.pollTerminalNetworkHeaders({
    url: 'http://example.test/profile',
    method: 'GET',
    field: 'request_headers',
    maxWaitMs: 50,
  });
  assert.ok(fallbackPolls >= 2, `expected multiple polls until deadline, got ${fallbackPolls}`);
  assert.deepEqual(fallback, { accept: 'application/json', 'x-request': 'B' });
  assert.equal(fallback?.cookie, undefined, 'fallback must never leak Request A cookie');

  page.markClosed();
  fallbackPage.markClosed();
});

// ---------------------------------------------------------------------------
// Fix 5: Formula/playright.rb build.head? packaging parity
// ---------------------------------------------------------------------------

test('Fix 5: Formula/playright.rb build.head? installs full bin/* and reporter.{js,d.ts} and staged wrapper runs cleanly', async () => {
  const formulaPath = path.join(repoRoot, 'Formula/playright.rb');
  const formula = fs.readFileSync(formulaPath, 'utf8');

  const headMatch = /if build\.head\?([\s\S]*?)\n\s*else\b/.exec(formula);
  assert.ok(headMatch, 'Could not find `if build.head?` branch in Formula/playright.rb');
  const headBlock = headMatch[1];

  assert.match(
    headBlock,
    /\(pkgshare\/"sdk\/test\/bin"\)\.install Dir\["packages\/test\/bin\/\*"\]/,
    'build.head? must install all files in packages/test/bin/*'
  );
  assert.doesNotMatch(
    headBlock,
    /install "packages\/test\/bin\/playright\.mjs"/,
    'build.head? must not install only packages/test/bin/playright.mjs'
  );
  assert.match(
    headBlock,
    /\(pkgshare\/"sdk\/test"\)\.install "packages\/test\/reporter\.js"/,
    'build.head? must install packages/test/reporter.js'
  );
  assert.match(
    headBlock,
    /\(pkgshare\/"sdk\/test"\)\.install "packages\/test\/reporter\.d\.ts"/,
    'build.head? must install packages/test/reporter.d.ts'
  );

  // Stage a simulated Homebrew HEAD sdk/test tree and verify bin/playright.mjs + resolveBinary.mjs work cleanly.
  const tmpDir = makeTempDir('playright-wave1-brew-');
  const sdkStage = path.join(tmpDir, 'sdk/test');
  try {
    fs.mkdirSync(path.join(sdkStage, 'bin'), { recursive: true });
    fs.mkdirSync(path.join(sdkStage, 'dist'), { recursive: true });
    for (const f of ['package.json', 'test.js', 'test.d.ts', 'reporter.js', 'reporter.d.ts']) {
      fs.copyFileSync(path.join(pkgRoot, f), path.join(sdkStage, f));
    }
    for (const f of fs.readdirSync(path.join(pkgRoot, 'bin'))) {
      fs.copyFileSync(path.join(pkgRoot, 'bin', f), path.join(sdkStage, 'bin', f));
    }
    for (const f of fs.readdirSync(path.join(pkgRoot, 'dist'))) {
      const src = path.join(pkgRoot, 'dist', f);
      if (fs.statSync(src).isFile()) {
        fs.copyFileSync(src, path.join(sdkStage, 'dist', f));
      }
    }
    fs.chmodSync(path.join(sdkStage, 'bin/playright.mjs'), 0o755);

    const fakeBin = path.join(tmpDir, 'fake-playright');
    fs.writeFileSync(
      fakeBin,
      '#!/bin/sh\necho "staged-ok:$PLAYRIGHT_TEST_PKG_DIR:$*"\n',
      { mode: 0o755 }
    );

    const res = spawnSync(process.execPath, [path.join(sdkStage, 'bin/playright.mjs'), '--version'], {
      encoding: 'utf8',
      env: {
        ...process.env,
        PLAYRIGHT_BINARY_PATH: fakeBin,
        PLAYRIGHT_TEST_PKG_DIR: '',
      },
    });
    assert.equal(res.status, 0, `staged playright.mjs failed:\n${res.stderr}\n${res.stdout}`);
    assert.match(res.stdout, /staged-ok:.*sdk\/test:--version/);

    // Verify staged reporter.js also imports cleanly.
    const reporterMod = await import(pathToFileURL(path.join(sdkStage, 'reporter.js')).href);
    assert.ok(reporterMod !== null && typeof reporterMod === 'object');
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});
