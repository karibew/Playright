import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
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

test('P0-D: ClockImpl validates options, guards missing __prClock, omits WebKit trailing semicolon, and parses empty string as 0', async () => {
  const initScripts = [];
  const evalScripts = [];
  const clock = new ClockImpl({
    addInitScript: async (s) => {
      initScripts.push(s);
    },
    evaluateInAllFrames: async (s, awaitPromise) => {
      evalScripts.push({ script: s, awaitPromise });
    },
    browserName: () => 'webkit',
  });

  await assert.rejects(
    () => clock.install({ bogusOpt: 1 }),
    /unsupported option "bogusOpt" in clock\.install\(\)/
  );

  await clock.install({ time: '' });
  assert.equal(initScripts.length, 2);
  assert.equal(evalScripts.length, 2);
  assert.ok(!evalScripts[0].script.trimEnd().endsWith(';'), 'install script must omit trailing semicolon for WebKit');
  assert.match(evalScripts[1].script, /if \(!globalThis\.__prClock\) return;/);
  assert.match(evalScripts[1].script, /install\(0\)/);
  assert.equal(evalScripts[1].awaitPromise, true);
});

test('P0-E: programmatic browserType.launch & request.newContext enforce strict options and fail-closed guards', async () => {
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

  // PLAYRIGHT_SOCKET pointing at a regular file or symlink MUST fail closed without auto-spawning.
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-sock-check-'));
  const fakeSock = path.join(tmpDir, 'not-a-socket');
  fs.writeFileSync(fakeSock, 'nope');
  const prevSock = process.env.PLAYRIGHT_SOCKET;
  const prevRemote = process.env.PLAYRIGHT_REMOTE;
  process.env.PLAYRIGHT_SOCKET = fakeSock;
  delete process.env.PLAYRIGHT_REMOTE;
  try {
    await assert.rejects(
      () => chromium.launch(),
      /refusing to connect to non-socket or symlink/
    );
  } finally {
    if (prevSock === undefined) delete process.env.PLAYRIGHT_SOCKET;
    else process.env.PLAYRIGHT_SOCKET = prevSock;
    if (prevRemote === undefined) delete process.env.PLAYRIGHT_REMOTE;
    else process.env.PLAYRIGHT_REMOTE = prevRemote;
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});
