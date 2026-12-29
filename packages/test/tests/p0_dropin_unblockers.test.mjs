import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import vm from 'node:vm';

import {
  chromium,
  webkit,
  firefox,
  request,
  selectors,
  errors,
} from '../src/index.ts';
import { getTestIdAttribute } from '../src/selectors.ts';
import { ClockImpl } from '../src/clock.ts';
import { BrowserContextImpl } from '../src/browserContext.ts';
import { PageImpl } from '../src/page.ts';
import { buildColdStartEnv, makeBrowser, warnWarmDaemonLaunchMismatch } from '../src/browser.ts';
import { DaemonSocketClient, PlayRightRpcError, testAbortState } from '../src/ipc.ts';
import { DEFAULT_ACTION_TIMEOUT_MS, DEFAULT_NAVIGATION_TIMEOUT_MS } from '../src/networkTypes.ts';

function fakeClient() {
  return {
    send: async () => ({ status: 'ok', data: { payload: null } }),
    setSessionSlowMo: () => {},
    setSessionHook: () => {},
    close: () => {},
  };
}

test('P0-A: use.actionTimeout caps actions and NEVER caps navigations while imperative setDefaultTimeout still does', () => {
  const page = new PageImpl(fakeClient(), '/tmp/fake.sock', 's1', {
    actionTimeout: 200,
  });
  const ctx = new BrowserContextImpl(page);

  assert.equal(page.defaultTimeout, 200);
  assert.equal(page.navigationTimeout, DEFAULT_NAVIGATION_TIMEOUT_MS);
  assert.equal(page.hasExplicitActionTimeout(), true);

  // Explicit navigationTimeout in initOptions applies to navigations only.
  const pageNav = new PageImpl(fakeClient(), '/tmp/fake.sock', 's2', {
    actionTimeout: 200,
    navigationTimeout: 4500,
  });
  new BrowserContextImpl(pageNav);
  assert.equal(pageNav.defaultTimeout, 200);
  assert.equal(pageNav.navigationTimeout, 4500);

  // Imperative context.setDefaultTimeout applies to both actions and navigations when no nav override is set.
  ctx.setDefaultTimeout(750);
  assert.equal(page.defaultTimeout, 750);
  assert.equal(page.navigationTimeout, 750);

  // Imperative context.setDefaultNavigationTimeout overrides context.setDefaultTimeout for navigations.
  ctx.setDefaultNavigationTimeout(1250);
  assert.equal(page.defaultTimeout, 750);
  assert.equal(page.navigationTimeout, 1250);

  // Imperative page.setDefaultTimeout overrides context.setDefaultNavigationTimeout on that page.
  page.setDefaultTimeout(3000);
  assert.equal(page.defaultTimeout, 3000);
  assert.equal(page.navigationTimeout, 3000);

  // Imperative page.setDefaultNavigationTimeout wins over page.setDefaultTimeout.
  page.setDefaultNavigationTimeout(900);
  assert.equal(page.defaultTimeout, 3000);
  assert.equal(page.navigationTimeout, 900);

  // Default fallback when neither actionTimeout nor navigationTimeout is configured.
  const bare = new PageImpl(fakeClient(), '/tmp/fake.sock', 's3', {});
  new BrowserContextImpl(bare);
  assert.equal(bare.defaultTimeout, DEFAULT_ACTION_TIMEOUT_MS);
  assert.equal(bare.navigationTimeout, DEFAULT_NAVIGATION_TIMEOUT_MS);
});

test('P0-B: selectors.setTestIdAttribute rejects empty and whitespace-only attribute names', () => {
  const prev = getTestIdAttribute();
  try {
    assert.throws(() => selectors.setTestIdAttribute(''), /non-empty string/);
    assert.throws(() => selectors.setTestIdAttribute('   '), /non-empty string/);
    assert.throws(() => selectors.setTestIdAttribute('\t\n'), /non-empty string/);
    selectors.setTestIdAttribute('data-qa');
    assert.equal(getTestIdAttribute(), 'data-qa');
  } finally {
    selectors.setTestIdAttribute(prev);
  }
});

test('P0-D: ClockImpl validates args before injecting, initializes real time on fastForward, rejects invalid dates/spoofed objects, and omits WebKit trailing semicolon', async () => {
  const initScripts = [];
  const evalScripts = [];
  const makeHost = () => ({
    addInitScript: async (s) => {
      initScripts.push(s);
    },
    evaluateInAllFrames: async (s, awaitPromise) => {
      evalScripts.push({ script: s, awaitPromise });
    },
    browserName: () => 'webkit',
  });

  // Invalid options/args MUST reject BEFORE mutating page globals (zero scripts injected).
  const clock1 = new ClockImpl(makeHost());
  await assert.rejects(
    () => clock1.install({ bogusOpt: 1 }),
    /unsupported option "bogusOpt" in clock\.install\(\)/
  );
  await assert.rejects(() => clock1.install({ time: '' }), /Invalid date/);
  await assert.rejects(() => clock1.install({ time: Number.NaN }), /Invalid date/);
  await assert.rejects(() => clock1.install({ time: Number.POSITIVE_INFINITY }), /Invalid date/);
  await assert.rejects(() => clock1.fastForward('99:99'), /Invalid time/);
  let calls = 0;
  const spoofedDate = {
    getTime() {
      return calls++ === 0 ? 0 : '0); globalThis.__INJECTED = 1; //';
    },
  };
  await assert.rejects(() => clock1.setFixedTime(spoofedDate), /Invalid date/);
  assert.equal(initScripts.length, 0, 'invalid arguments must not inject clock scripts');
  assert.equal(evalScripts.length, 0, 'invalid arguments must not evaluate clock scripts');

  // Explicit time: 0 still works cleanly with a single install(0) and no WebKit trailing semicolon.
  await clock1.install({ time: 0 });
  assert.equal(initScripts.length, 2);
  assert.equal(evalScripts.length, 2);
  assert.ok(!evalScripts[0].script.trimEnd().endsWith(';'), 'install script must omit trailing semicolon for WebKit');
  assert.match(evalScripts[1].script, /if \(!globalThis\.__prClock\) return;/);
  assert.match(evalScripts[1].script, /install\(0\)/);
  assert.equal(evalScripts[1].awaitPromise, true);

  // Calling fastForward() without prior install() initializes real Date.now() instead of 1970.
  initScripts.length = 0;
  evalScripts.length = 0;
  const clock2 = new ClockImpl(makeHost());
  const before = Date.now();
  await clock2.fastForward(60_000);
  assert.equal(evalScripts.length, 3);
  const installMatch = evalScripts[1].script.match(/controller\.install\((\d+)\)/);
  assert.ok(installMatch, `expected initial install(realNow), got: ${evalScripts[1].script}`);
  assert.ok(Number(installMatch[1]) >= before - 1000, 'fastForward without install must start at real time, not 1970');
  assert.match(evalScripts[2].script, /controller\.fastForward\(60000\)/);
});

test('P0-E: programmatic browserType.launch & request.newContext enforce strict options, fail-closed guards, bounded timeouts, and mismatch warnings', async () => {
  assert.equal(chromium.name(), 'chromium');
  assert.equal(webkit.name(), 'webkit');
  assert.equal(firefox.name(), 'firefox');

  await assert.rejects(
    () => firefox.launch(),
    /UnsupportedByEngine.*firefox\.launch/
  );
  await assert.rejects(
    () => chromium.launch({ bogusLaunchOpt: true }),
    /unsupported option "bogusLaunchOpt" in browserType\.launch\(\)/
  );
  await assert.rejects(
    () => chromium.launch({ timeout: Number.POSITIVE_INFINITY }),
    /non-negative finite number/
  );
  await assert.rejects(
    () => chromium.launch({ timeout: -5 }),
    /non-negative finite number/
  );
  await assert.rejects(
    () => webkit.launch({ args: ['--no-sandbox'] }),
    /UnsupportedByEngine.*webkit\.launch.*args/
  );
  await assert.rejects(
    () => webkit.launch({ proxy: { server: 'http://127.0.0.1:8080' } }),
    /UnsupportedByEngine.*webkit\.launch.*proxy/
  );
  await assert.rejects(
    () => webkit.launch({ env: { FOO: 'bar' } }),
    /UnsupportedByEngine.*webkit\.launch.*env/
  );
  await assert.rejects(
    () => request.newContext({ bogusReqOpt: 1 }),
    /unsupported option "bogusReqOpt" in request\.newContext\(\)/
  );

  // warnWarmDaemonLaunchMismatch uses actual DaemonLaunchInfo fields (`headless`, `has_ignore_default_args`).
  const origErr = console.error;
  const warns = [];
  console.error = (...a) => warns.push(a.join(' '));
  try {
    warnWarmDaemonLaunchMismatch({ headless: false }, { headless: true, has_ignore_default_args: false });
    assert.equal(warns.length, 1);
    assert.match(warns[0], /headless=false/);
    warns.length = 0;
    warnWarmDaemonLaunchMismatch({ ignoreDefaultArgs: false }, { headless: true, has_ignore_default_args: false });
    assert.equal(warns.length, 0, 'matching ignoreDefaultArgs: false must not emit false warning');
  } finally {
    console.error = origErr;
  }

  // PLAYRIGHT_SOCKET pointing at regular file, dangling symlink, or hung socket MUST fail closed
  // with bounded timeout and ZERO DaemonSocketClient leaks.
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-sock-check-'));
  const fakeSock = path.join(tmpDir, 'not-a-socket');
  fs.writeFileSync(fakeSock, 'nope');
  const danglingLink = path.join(tmpDir, 'dangling.sock');
  fs.symlinkSync(path.join(tmpDir, 'does-not-exist.sock'), danglingLink);
  const hungSock = path.join(tmpDir, 'hung.sock');
  const hungServer = net.createServer(() => {
    // Intentionally accept and never reply.
  });
  await new Promise((resolve) => hungServer.listen(hungSock, resolve));

  const prevSock = process.env.PLAYRIGHT_SOCKET;
  const prevRemote = process.env.PLAYRIGHT_REMOTE;
  delete process.env.PLAYRIGHT_REMOTE;
  const clientsBefore = testAbortState().clients.size;
  try {
    process.env.PLAYRIGHT_SOCKET = fakeSock;
    await assert.rejects(
      () => chromium.launch(),
      /refusing to connect to non-socket or symlink/
    );
    assert.equal(testAbortState().clients.size, clientsBefore, 'no client leak on non-socket refusal');

    process.env.PLAYRIGHT_SOCKET = danglingLink;
    await assert.rejects(
      () => chromium.launch(),
      /refusing to connect to non-socket or symlink/
    );
    assert.equal(testAbortState().clients.size, clientsBefore, 'no client leak on dangling symlink refusal');

    process.env.PLAYRIGHT_SOCKET = hungSock;
    const t0 = Date.now();
    await assert.rejects(
      () => chromium.launch({ timeout: 150 }),
      /timed out/i
    );
    assert.ok(Date.now() - t0 < 2000, 'launch({ timeout: 150 }) must reject promptly on hung socket');
    assert.equal(testAbortState().clients.size, clientsBefore, 'no client leak on hung socket timeout');
  } finally {
    hungServer.close();
    if (prevSock === undefined) delete process.env.PLAYRIGHT_SOCKET;
    else process.env.PLAYRIGHT_SOCKET = prevSock;
    if (prevRemote === undefined) delete process.env.PLAYRIGHT_REMOTE;
    else process.env.PLAYRIGHT_REMOTE = prevRemote;
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test('P0 regressions: waitForEvent("close") resolves, pauseAt(<pastDate>) works without install, browser.newPage closes implicit context, and shared connect timeout does not nuke siblings', async () => {
  // 1. SDK B1: waitForEvent('close') resolves cleanly on page.close() and context.close(),
  //    while non-'close' waiters reject on close and unmatched 'close' predicates clean up.
  {
    const p1 = new PageImpl(fakeClient(), '/tmp/fake.sock', 's-close-1', {});
    const c1 = new BrowserContextImpl(p1);
    const p1Close = p1.waitForEvent('close');
    const p1Req = p1.waitForEvent('request');
    await p1.close();
    await p1Close;
    await assert.rejects(() => p1Req, /Target page, context or browser has been closed/);
    await c1.close();

    const p2 = new PageImpl(fakeClient(), '/tmp/fake.sock', 's-close-2', {});
    const c2 = new BrowserContextImpl(p2);
    const p2Close = p2.waitForEvent('close');
    const p2CloseSyncPred = p2.waitForEvent('close', () => true);
    const p2CloseAsyncPred = p2.waitForEvent('close', async () => true);
    const c2Close = c2.waitForEvent('close');
    const c2CloseSyncPred = c2.waitForEvent('close', () => true);
    const c2CloseAsyncPred = c2.waitForEvent('close', async () => true);
    const c2Never = c2.waitForEvent('close', () => false);
    const c2AsyncNever = c2.waitForEvent('close', async () => false);
    const c2Page = c2.waitForEvent('page');
    await c2.close();
    await p2Close;
    await p2CloseSyncPred;
    await p2CloseAsyncPred;
    assert.equal(await c2Close, c2);
    assert.equal(await c2CloseSyncPred, c2);
    assert.equal(await c2CloseAsyncPred, c2);
    await assert.rejects(() => c2Never, /Target page, context or browser has been closed/);
    await assert.rejects(() => c2AsyncNever, /Target page, context or browser has been closed/);
    await assert.rejects(() => c2Page, /Target page, context or browser has been closed/);
  }

  // 2. SDK B2 / Edge B1: page.clock.pauseAt(<pastDate>) without prior install() succeeds in real CLOCK_SOURCE VM.
  {
    const sandbox = {
      Date,
      Math,
      Number,
      Object,
      Array,
      Map,
      Set,
      Symbol,
      Reflect,
      Error,
      TypeError,
      DOMException,
      AbortController,
      MessageChannel,
      Intl,
      Event: class Event {},
      performance,
      setTimeout,
      clearTimeout,
      setInterval,
      clearInterval,
      console,
    };
    sandbox.globalThis = sandbox;
    const ctx = vm.createContext(sandbox);
    const clock = new ClockImpl({
      addInitScript: async () => {},
      evaluateInAllFrames: async (script) => {
        const res = vm.runInContext(script, ctx);
        await res;
      },
      browserName: () => 'chromium',
    });
    const pastMs = Date.parse('2024-02-02T10:00:00.000Z');
    await clock.pauseAt(new Date(pastMs));
    assert.equal(vm.runInContext('Date.now()', ctx), pastMs);
    await clock.fastForward(5_000);
    assert.equal(vm.runInContext('Date.now()', ctx), pastMs + 5_000);
  }

  // 3. SDK B3 & S5: browser.newPage() closes implicit context & releases daemon lease on page.close(),
  //    concurrent browser.close() awaits teardown, and post-close CDP/tracing reject.
  {
    let released = 0;
    let leaseSeq = 0;
    const client = {
      send: async (sid, cmd) => {
        if (cmd === 'lease_test_context') {
          leaseSeq++;
          return { status: 'ok', data: { payload: { session_id: `sess-${leaseSeq}`, browser_version: '130.0' } } };
        }
        if (cmd === 'release_test_context') {
          released++;
          return { status: 'ok', data: { payload: [] } };
        }
        return { status: 'ok', data: { payload: null } };
      },
      setSessionSlowMo: () => {},
      setSessionHook: () => {},
      close: () => {},
    };
    const extraContexts = [];
    const browser = makeBrowser({
      client,
      socketPath: '/tmp/fake.sock',
      engine: 'chromium',
      configDir: process.cwd(),
      baseUse: () => ({}),
      mainContext: () => null,
      extraContexts,
      browserCdpSessions: [],
      browserTracingState: { active: false },
      ownClient: false,
      initialVersion: '130.0',
    });
    const page = await browser.newPage();
    assert.equal(browser.contexts().length, 1);
    assert.equal(extraContexts.length, 1);
    await page.close();
    assert.equal(browser.contexts().length, 0);
    assert.equal(extraContexts.length, 0);
    assert.equal(released, 1, 'closing browser.newPage() must release its implicit daemon context');

    let disconnectedCount = 0;
    browser.on('disconnected', () => { disconnectedCount++; });
    await Promise.all([browser.close(), browser.close()]);
    assert.equal(disconnectedCount, 1);
    await assert.rejects(() => browser.newBrowserCDPSession(), /closed/i);
    await assert.rejects(() => browser.startTracing(), /closed/i);
    await assert.rejects(() => browser.stopTracing(), /closed/i);
  }

  // 4. SDK S6: buildColdStartEnv({ headless: true }) clears inherited PLAYRIGHT_HEADED=1 & stale JSON.
  {
    const prevHeaded = process.env.PLAYRIGHT_HEADED;
    const prevJson = process.env.PLAYRIGHT_LAUNCH_OPTIONS_JSON;
    process.env.PLAYRIGHT_HEADED = '1';
    process.env.PLAYRIGHT_LAUNCH_OPTIONS_JSON = '{"stale":true}';
    try {
      const env = buildColdStartEnv({ headless: true });
      assert.equal(env.PLAYRIGHT_HEADED, undefined);
      assert.equal(JSON.parse(env.PLAYRIGHT_LAUNCH_OPTIONS_JSON).headless, true);
    } finally {
      if (prevHeaded === undefined) delete process.env.PLAYRIGHT_HEADED;
      else process.env.PLAYRIGHT_HEADED = prevHeaded;
      if (prevJson === undefined) delete process.env.PLAYRIGHT_LAUNCH_OPTIONS_JSON;
      else process.env.PLAYRIGHT_LAUNCH_OPTIONS_JSON = prevJson;
    }
  }

  // 5. SDK M2: use.navigationTimeout beats imperative context.setDefaultTimeout() for navigations.
  {
    const pNav = new PageImpl(fakeClient(), '/tmp/fake.sock', 's-nav-prec', {
      navigationTimeout: 60_000,
    });
    const cNav = new BrowserContextImpl(pNav);
    cNav.setDefaultTimeout(5_000);
    assert.equal(pNav.defaultTimeout, 5_000);
    assert.equal(pNav.navigationTimeout, 60_000);
  }

  // 5b. SDK S1 (final audit): evaluateInAllFramesMainWorld MUST rethrow wire SCRIPT_EVALUATION_ERROR
  //     even when its message contains "not found", while ignoring WebKit "Target frame could not be found".
  {
    let mode = 'script_err';
    const evalClient = {
      send: async (_sid, cmd) => {
        if (cmd === 'list_frames') return { status: 'ok', data: { payload: [] } };
        if (cmd === 'eval') {
          if (mode === 'script_err') {
            throw new PlayRightRpcError({
              code: 'SCRIPT_EVALUATION_ERROR',
              message: 'Error: user record not found',
              retryable: false,
            });
          }
          throw new PlayRightRpcError({
            code: 'SCRIPT_EVALUATION_ERROR',
            message: 'Unable to execute JavaScript: Target frame could not be found in the page (line 0)',
            retryable: false,
          });
        }
        return { status: 'ok', data: { payload: null } };
      },
      setSessionSlowMo: () => {},
      setSessionHook: () => {},
      close: () => {},
    };
    const pEval = new PageImpl(evalClient, '/tmp/fake.sock', 's-eval-err', {});
    await assert.rejects(
      () => pEval.evaluateInAllFramesMainWorld('throw 1', true),
      /user record not found/
    );
    mode = 'webkit_frame_gone';
    await pEval.evaluateInAllFramesMainWorld('1', true);
  }

  // 6. SDK S1: DaemonSocketClient.connectWithTimeout() does NOT destroy a shared connecting socket
  //    when a fast caller times out while a slower sibling caller is still waiting.
  {
    const server = net.createServer((sock) => {
      let buf = Buffer.alloc(0);
      let authed = false;
      sock.on('data', (chunk) => {
        buf = Buffer.concat([buf, chunk]);
        if (!authed) {
          if (buf.length >= 5) {
            const len = buf.readUInt32LE(1);
            if (buf.length >= 5 + len) {
              buf = buf.subarray(5 + len);
              authed = true;
              // Delay auth reply by 120ms so caller A (40ms) times out while caller B (2000ms) succeeds!
              setTimeout(() => {
                if (sock.destroyed) return;
                const resp = JSON.stringify({ ok: true });
                const b = Buffer.allocUnsafe(4 + Buffer.byteLength(resp));
                b.writeUInt32LE(Buffer.byteLength(resp), 0);
                b.write(resp, 4);
                sock.write(b);
              }, 120);
            }
          }
          return;
        }
        while (buf.length >= 4) {
          const len = buf.readUInt32LE(0);
          if (buf.length < 4 + len) break;
          const req = JSON.parse(buf.subarray(4, 4 + len).toString('utf8'));
          buf = buf.subarray(4 + len);
          const env = JSON.stringify({
            protocol_version: 1,
            request_id: req.request_id,
            session_id: req.session_id,
            status: 'ok',
            elapsed_ms: 1,
            data: { kind: 'ok', payload: { pong: true } },
          });
          const frame = Buffer.allocUnsafe(4 + Buffer.byteLength(env));
          frame.writeUInt32LE(Buffer.byteLength(env), 0);
          frame.write(env, 4);
          sock.write(frame);
        }
      });
    });
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
    const addr = server.address();
    const prevRemote = process.env.PLAYRIGHT_REMOTE;
    const prevToken = process.env.PLAYRIGHT_REMOTE_TOKEN;
    process.env.PLAYRIGHT_REMOTE = `tcp://127.0.0.1:${addr.port}`;
    process.env.PLAYRIGHT_REMOTE_TOKEN = 'test-token';
    const client = new DaemonSocketClient('');
    try {
      const [resA, resB] = await Promise.allSettled([
        client.send('default', 'status', undefined, { timeoutMs: 40 }),
        client.send('default', 'status', undefined, { timeoutMs: 2000 }),
      ]);
      assert.equal(resA.status, 'rejected');
      assert.ok(resA.reason instanceof errors.TimeoutError, `expected TimeoutError, got ${resA.reason}`);
      assert.equal(resB.status, 'fulfilled', `sibling caller must succeed, got ${resB.status === 'rejected' ? resB.reason : ''}`);
      assert.equal(resB.value.status, 'ok');
    } finally {
      client.close();
      server.close();
      if (prevRemote === undefined) delete process.env.PLAYRIGHT_REMOTE;
      else process.env.PLAYRIGHT_REMOTE = prevRemote;
      if (prevToken === undefined) delete process.env.PLAYRIGHT_REMOTE_TOKEN;
      else process.env.PLAYRIGHT_REMOTE_TOKEN = prevToken;
    }
  }
});
