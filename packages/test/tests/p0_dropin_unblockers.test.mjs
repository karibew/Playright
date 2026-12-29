import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';

import {
  chromium,
  webkit,
  firefox,
  request,
  selectors,
} from '../src/index.ts';
import { getTestIdAttribute } from '../src/selectors.ts';
import { ClockImpl } from '../src/clock.ts';
import { BrowserContextImpl } from '../src/browserContext.ts';
import { PageImpl } from '../src/page.ts';
import { warnWarmDaemonLaunchMismatch } from '../src/browser.ts';
import { testAbortState } from '../src/ipc.ts';
import { DEFAULT_ACTION_TIMEOUT_MS, DEFAULT_NAVIGATION_TIMEOUT_MS } from '../src/networkTypes.ts';

function fakeClient() {
  return {
    send: async () => ({ status: 'ok', data: { payload: null } }),
    setSessionSlowMo: () => {},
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
