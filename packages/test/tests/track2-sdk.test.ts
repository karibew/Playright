import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { describe, it } from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';

import { devices } from '../src/index.ts';
import { assertSupportedOptions } from '../src/optionGuard.ts';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const pkgRoot = path.resolve(__dirname, '..');
const distIndexJs = path.join(pkgRoot, 'dist', 'index.js');
const distWorkerJs = path.join(pkgRoot, 'dist', 'worker.js');

async function startMockDaemon(sockPath: string) {
  const leaseRequests: Array<Record<string, unknown>> = [];
  let nextSess = 1;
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
        let payload: Record<string, unknown> = {};
        if (req.command?.type === 'lease_test_context') {
          const cmdArgs = (req.command.args ?? {}) as Record<string, unknown>;
          leaseRequests.push(cmdArgs);
          payload = {
            session_id: `mock-sess-${nextSess++}`,
            url: 'about:blank',
            viewport: cmdArgs.viewport ?? { width: 1280, height: 720 },
          };
        } else if (req.command?.type === 'warm_engine') {
          payload = { ready: true, browser_version: '136.0.0.0' };
        }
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
  await new Promise<void>((resolve) => server.listen(sockPath, resolve));
  return {
    leaseRequests,
    close: () => new Promise<void>((resolve) => server.close(() => resolve())),
  };
}

function runWorker(
  job: Record<string, unknown>,
  options?: { closeStdinOnReady?: boolean }
): Promise<{ status: number | null; stdout: string; stderr: string }> {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, [distWorkerJs], {
      env: { ...process.env, PLAYRIGHT_WORKER_JOB: JSON.stringify(job) },
      stdio: [options?.closeStdinOnReady ? 'pipe' : 'ignore', 'pipe', 'pipe'],
    });
    let stdout = '';
    let stderr = '';
    let sentDone = false;
    child.stdout.on('data', (c) => {
      const text = c.toString('utf8');
      stdout += text;
      if (options?.closeStdinOnReady && !sentDone && stdout.includes('__PR_GLOBAL_READY__:')) {
        sentDone = true;
        child.stdin?.end('\n');
      }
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
  });
}

function parseTestResults(stdout: string): Array<Record<string, unknown>> {
  return stdout
    .split('\n')
    .filter((l) => l.startsWith('__PR_EVENT__:'))
    .map((l) => JSON.parse(l.slice('__PR_EVENT__:'.length)) as Record<string, unknown>)
    .filter((e) => e.type === 'test_result');
}

describe('Track 2 SDK: ./reporter subpath and Playwright reporter types', () => {
  it('declares ./reporter export in package.json and ships runtime + declaration entries', async () => {
    const pkg = JSON.parse(fs.readFileSync(path.join(pkgRoot, 'package.json'), 'utf8'));
    assert.ok(pkg.exports['./reporter'], 'package.json must declare "./reporter" export');
    assert.equal(pkg.exports['./reporter'].types, './dist/reporter.d.ts');
    assert.equal(pkg.exports['./reporter'].import, './dist/reporter.js');
    assert.equal(pkg.exports['./reporter'].bun, './src/reporterTypes.ts');
    assert.ok(pkg.files.includes('reporter.js'), 'package.json files must include reporter.js');
    assert.ok(pkg.files.includes('reporter.d.ts'), 'package.json files must include reporter.d.ts');

    const rootReporterJs = path.join(pkgRoot, 'reporter.js');
    const rootReporterDts = path.join(pkgRoot, 'reporter.d.ts');
    const distReporterJs = path.join(pkgRoot, 'dist', 'reporter.js');
    const distReporterDts = path.join(pkgRoot, 'dist', 'reporter.d.ts');

    assert.ok(fs.existsSync(rootReporterJs), 'packages/test/reporter.js must exist');
    assert.ok(fs.existsSync(rootReporterDts), 'packages/test/reporter.d.ts must exist');
    assert.ok(fs.existsSync(distReporterJs), 'packages/test/dist/reporter.js must exist');
    assert.ok(fs.existsSync(distReporterDts), 'packages/test/dist/reporter.d.ts must exist');

    // Runtime import must succeed cleanly.
    const mod = await import(pathToFileURL(rootReporterJs).href);
    assert.equal(typeof mod, 'object');

    const dts = fs.readFileSync(distReporterDts, 'utf8');
    for (const iface of [
      'Reporter',
      'FullConfig',
      'FullResult',
      'Suite',
      'TestCase',
      'TestResult',
      'TestStep',
      'TestError',
      'Location',
    ]) {
      assert.match(
        dts,
        new RegExp(`export\\s+(?:interface|type)\\s+${iface}\\b`),
        `dist/reporter.d.ts must export ${iface}`
      );
    }
  });
});

describe('Track 2 SDK: realistic devices presets and defaultBrowserType handling', () => {
  const expectedDevices: Array<{
    name: string;
    browserType: 'chromium' | 'webkit' | 'firefox';
    isMobile: boolean;
    hasTouch: boolean;
    uaPattern: RegExp;
  }> = [
    { name: 'Desktop Chrome', browserType: 'chromium', isMobile: false, hasTouch: false, uaPattern: /Chrome\// },
    { name: 'Desktop Safari', browserType: 'webkit', isMobile: false, hasTouch: false, uaPattern: /Safari\// },
    { name: 'Desktop Edge', browserType: 'chromium', isMobile: false, hasTouch: false, uaPattern: /Edg\// },
    { name: 'Desktop Firefox', browserType: 'firefox', isMobile: false, hasTouch: false, uaPattern: /Firefox\// },
    { name: 'iPhone 13', browserType: 'webkit', isMobile: true, hasTouch: true, uaPattern: /iPhone/ },
    { name: 'iPhone 14', browserType: 'webkit', isMobile: true, hasTouch: true, uaPattern: /iPhone/ },
    { name: 'iPhone 15', browserType: 'webkit', isMobile: true, hasTouch: true, uaPattern: /iPhone/ },
    { name: 'Pixel 5', browserType: 'chromium', isMobile: true, hasTouch: true, uaPattern: /Pixel 5/ },
    { name: 'Pixel 7', browserType: 'chromium', isMobile: true, hasTouch: true, uaPattern: /Pixel 7/ },
    { name: 'iPad (gen 7)', browserType: 'webkit', isMobile: true, hasTouch: true, uaPattern: /iPad/ },
    { name: 'iPad Pro 11', browserType: 'webkit', isMobile: true, hasTouch: true, uaPattern: /iPad/ },
  ];

  it('populates realistic viewport, DPR, userAgent, isMobile, hasTouch, and defaultBrowserType', () => {
    for (const spec of expectedDevices) {
      const preset = devices[spec.name];
      assert.ok(preset, `missing preset ${spec.name}`);
      assert.equal(preset.defaultBrowserType, spec.browserType, `${spec.name} defaultBrowserType`);
      assert.equal(preset.isMobile, spec.isMobile, `${spec.name} isMobile`);
      assert.equal(preset.hasTouch, spec.hasTouch, `${spec.name} hasTouch`);
      assert.equal(typeof preset.viewport?.width, 'number', `${spec.name} viewport.width`);
      assert.equal(typeof preset.viewport?.height, 'number', `${spec.name} viewport.height`);
      assert.ok((preset.deviceScaleFactor ?? 0) >= 1, `${spec.name} deviceScaleFactor`);
      assert.match(preset.userAgent ?? '', spec.uaPattern, `${spec.name} userAgent`);
      // Spreading any built-in device preset into browser.newContext must pass optionGuard.
      assert.doesNotThrow(
        () => assertSupportedOptions('browser.newContext', { ...preset }),
        `${spec.name} should pass optionGuard for browser.newContext`
      );
    }

    // Mutating a returned preset must NOT mutate the shared singleton.
    const copy = devices['Pixel 5'];
    if (copy.viewport) copy.viewport.width = 9999;
    assert.equal(devices['Pixel 5'].viewport?.width, 393);

    // Unknown options must STILL be rejected by optionGuard.
    assert.throws(
      () => assertSupportedOptions('browser.newContext', { ...devices['Pixel 5'], bogusFlag: true }),
      /unsupported option "bogusFlag" in browser\.newContext\(\)/
    );
  });

  it('maps defaultBrowserType in browser.newContext and rejects firefox with UnsupportedByEngine', async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-t2-dev-'));
    const sockPath = path.join(tmpDir, 'd.sock');
    const daemon = await startMockDaemon(sockPath);

    try {
      const indexUrl = JSON.stringify(pathToFileURL(distIndexJs).href);
      const specFile = path.join(tmpDir, 'devices.spec.mjs');
      fs.writeFileSync(
        specFile,
        `import { test, expect, devices } from ${indexUrl};

test('accepts Pixel 5 and Desktop Safari presets and rejects Desktop Firefox with UnsupportedByEngine', async ({ browser }) => {
  const pixelCtx = await browser.newContext({ ...devices['Pixel 5'] });
  await pixelCtx.close();

  const safariCtx = await browser.newContext({ ...devices['Desktop Safari'] });
  await safariCtx.close();

  let ffError = null;
  try {
    await browser.newContext({ ...devices['Desktop Firefox'] });
  } catch (err) {
    ffError = err;
  }
  expect(ffError).not.toBeNull();
  expect(ffError.code).toBe('UnsupportedByEngine');
  expect(ffError.message).toContain('UnsupportedByEngine');
  expect(ffError.message).not.toContain('unsupported option');

  // Explicit engine override allows using Firefox device descriptor on Chromium.
  const overridden = await browser.newContext({ ...devices['Desktop Firefox'], engine: 'chromium' });
  await overridden.close();
});
`,
        'utf8'
      );

      const res = await runWorker({
        socketPath: sockPath,
        specFiles: [specFile],
        resultsDir: path.join(tmpDir, 'out'),
        retries: 0,
        updateSnapshots: false,
        workerIndex: 0,
      });

      assert.equal(res.status, 0, `worker failed:\nstdout:\n${res.stdout}\nstderr:\n${res.stderr}`);
      const results = parseTestResults(res.stdout);
      assert.equal(results.length, 1);
      assert.equal(results[0].status, 'passed', String(results[0].errorMessage ?? ''));

      // Warmup leases have no user_agent (one for chromium, one for webkit);
      // test browser.newContext() leases carry the device user_agent.
      const warmupLeases = daemon.leaseRequests.filter((r) => r.user_agent === undefined);
      assert.deepEqual(
        warmupLeases.map((r) => r.engine),
        ['chromium', 'webkit']
      );

      const contextLeases = daemon.leaseRequests.filter((r) => typeof r.user_agent === 'string');
      assert.equal(contextLeases.length, 3, `expected 3 context leases, got ${contextLeases.length}`);
      assert.equal(contextLeases[0].engine, 'chromium');
      assert.equal(contextLeases[0].is_mobile, true);
      assert.equal(contextLeases[0].has_touch, true);
      assert.match(String(contextLeases[0].user_agent), /Pixel 5/);
      assert.equal('defaultBrowserType' in contextLeases[0], false);
      assert.equal('default_browser_type' in contextLeases[0], false);

      assert.equal(contextLeases[1].engine, 'webkit');
      assert.match(String(contextLeases[1].user_agent), /Safari\//);

      assert.equal(contextLeases[2].engine, 'chromium');
      assert.match(String(contextLeases[2].user_agent), /Firefox\//);
    } finally {
      await daemon.close();
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  it('rejects project/test use with Desktop Firefox (defaultBrowserType: firefox) with UnsupportedByEngine', async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-t2-ff-use-'));
    const sockPath = path.join(tmpDir, 'd.sock');
    const daemon = await startMockDaemon(sockPath);

    try {
      const indexUrl = JSON.stringify(pathToFileURL(distIndexJs).href);
      const specFile = path.join(tmpDir, 'firefox-use.spec.mjs');
      fs.writeFileSync(
        specFile,
        `import { test, devices } from ${indexUrl};
test.use({ ...devices['Desktop Firefox'] });
test('fails cleanly with UnsupportedByEngine', async ({ page }) => {
  await page.title();
});
`,
        'utf8'
      );

      const res = await runWorker({
        socketPath: sockPath,
        specFiles: [specFile],
        resultsDir: path.join(tmpDir, 'out'),
        retries: 0,
        updateSnapshots: false,
      });

      assert.equal(res.status, 0, res.stderr);
      const results = parseTestResults(res.stdout);
      assert.equal(results.length, 1);
      assert.equal(results[0].status, 'failed');
      assert.match(String(results[0].errorMessage), /UnsupportedByEngine/);
      assert.equal(daemon.leaseRequests.length, 0, 'must not lease a browser context for firefox');
    } finally {
      await daemon.close();
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  it('rejects beforeAll({ browser }) under projectUse defaultBrowserType: firefox without leasing chromium', async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-t2-ff-hook-'));
    const sockPath = path.join(tmpDir, 'd.sock');
    const daemon = await startMockDaemon(sockPath);

    try {
      const indexUrl = JSON.stringify(pathToFileURL(distIndexJs).href);
      const specFile = path.join(tmpDir, 'firefox-hook.spec.mjs');
      fs.writeFileSync(
        specFile,
        `import { test } from ${indexUrl};
test.beforeAll(async ({ browser }) => {
  const ctx = await browser.newContext();
  await ctx.close();
});
test('should fail in beforeAll with UnsupportedByEngine', () => {});
`,
        'utf8'
      );

      const res = await runWorker({
        socketPath: sockPath,
        specFiles: [specFile],
        projectUse: { defaultBrowserType: 'firefox' },
        resultsDir: path.join(tmpDir, 'out'),
        retries: 0,
        updateSnapshots: false,
      });

      assert.equal(res.status, 0, res.stderr);
      const results = parseTestResults(res.stdout);
      assert.equal(results.length, 1);
      assert.equal(results[0].status, 'failed');
      assert.match(String(results[0].errorMessage), /UnsupportedByEngine/);
      assert.equal(daemon.leaseRequests.length, 0, 'beforeAll must not warm or lease chromium for firefox');
    } finally {
      await daemon.close();
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });
});

describe('Track 2 SDK: tag grep/grepInvert, per-project retries/timeout, array globalHooks', () => {
  it('matches { tag } metadata in grep and grepInvert even when test title has no @ tag', async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-t2-tags-'));
    const sockPath = path.join(tmpDir, 'd.sock');
    const daemon = await startMockDaemon(sockPath);

    try {
      const indexUrl = JSON.stringify(pathToFileURL(distIndexJs).href);
      const specFile = path.join(tmpDir, 'tags.spec.mjs');
      fs.writeFileSync(
        specFile,
        `import { test, expect } from ${indexUrl};

test('plain login', { tag: '@smoke' }, () => {
  expect(1 + 1).toBe(2);
});

test('checkout flow', { tag: ['@regression', '@slow'] }, () => {
  expect(2 + 2).toBe(4);
});
`,
        'utf8'
      );

      // 1. --grep @smoke matches 'plain login' (whose title has NO '@' character).
      const grepRes = await runWorker({
        socketPath: sockPath,
        specFiles: [specFile],
        grep: '@smoke',
        resultsDir: path.join(tmpDir, 'out-grep'),
        retries: 0,
        updateSnapshots: false,
      });
      assert.equal(grepRes.status, 0, grepRes.stderr);
      const grepResults = parseTestResults(grepRes.stdout);
      assert.deepEqual(
        grepResults.map((r) => r.title),
        ['plain login']
      );

      // 2. --grep-invert @smoke excludes 'plain login' and runs only 'checkout flow'.
      const invertRes = await runWorker({
        socketPath: sockPath,
        specFiles: [specFile],
        grepInvert: '@smoke',
        resultsDir: path.join(tmpDir, 'out-invert'),
        retries: 0,
        updateSnapshots: false,
      });
      assert.equal(invertRes.status, 0, invertRes.stderr);
      const invertResults = parseTestResults(invertRes.stdout);
      assert.deepEqual(
        invertResults.map((r) => r.title),
        ['checkout flow']
      );

      // 3. Anchored title regex still matches 'plain login' cleanly.
      const anchorRes = await runWorker({
        socketPath: sockPath,
        specFiles: [specFile],
        grep: '^plain login$',
        resultsDir: path.join(tmpDir, 'out-anchor'),
        retries: 0,
        updateSnapshots: false,
      });
      assert.equal(anchorRes.status, 0, anchorRes.stderr);
      const anchorResults = parseTestResults(anchorRes.stdout);
      assert.deepEqual(
        anchorResults.map((r) => r.title),
        ['plain login']
      );

      // 4. Stateful /g RegExp in config.grep must not skip alternating tests via lastIndex.
      const gConfigPath = path.join(tmpDir, 'grep-g.config.mjs');
      fs.writeFileSync(gConfigPath, 'export default { grep: /@smoke/g };\n', 'utf8');
      const gSpecFile = path.join(tmpDir, 'tags-g.spec.mjs');
      fs.writeFileSync(
        gSpecFile,
        `import { test } from ${indexUrl};
test('first test', { tag: '@smoke' }, () => {});
test('second test', { tag: '@smoke' }, () => {});
`,
        'utf8'
      );
      const gRes = await runWorker({
        socketPath: sockPath,
        configPath: gConfigPath,
        specFiles: [gSpecFile],
        resultsDir: path.join(tmpDir, 'out-g'),
        retries: 0,
        updateSnapshots: false,
      });
      assert.equal(gRes.status, 0, gRes.stderr);
      const gResults = parseTestResults(gRes.stdout);
      assert.deepEqual(
        gResults.map((r) => r.title),
        ['first test', 'second test']
      );
    } finally {
      await daemon.close();
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  it('honors per-project retries and timeout while preserving describe.configure precedence', async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-t2-proj-'));
    const sockPath = path.join(tmpDir, 'd.sock');
    const daemon = await startMockDaemon(sockPath);

    try {
      const indexUrl = JSON.stringify(pathToFileURL(distIndexJs).href);
      const configPath = path.join(tmpDir, 'playright.config.mjs');
      fs.writeFileSync(
        configPath,
        `export default {
  retries: 0,
  timeout: 30000,
  projects: [
    { name: 'flaky', retries: 2, timeout: 1500 },
  ],
};
`,
        'utf8'
      );
      const specFile = path.join(tmpDir, 'project-overrides.spec.mjs');
      fs.writeFileSync(
        specFile,
        `import { test, expect } from ${indexUrl};

test('uses project retries and timeout', ({}, testInfo) => {
  expect(testInfo.timeout).toBe(1500);
  if (testInfo.retry < 2) {
    throw new Error('flaky attempt ' + testInfo.retry);
  }
});

test.describe('describe.configure overrides project retries and timeout', () => {
  test.describe.configure({ retries: 0, timeout: 2400 });

  test('fails on first attempt with configured timeout', ({}, testInfo) => {
    expect(testInfo.timeout).toBe(2400);
    throw new Error('fail-once-only');
  });
});
`,
        'utf8'
      );

      // Job omits job.retries and job.timeoutMs so project config provides them.
      const res = await runWorker({
        socketPath: sockPath,
        configPath,
        projectName: 'flaky',
        projectIndex: 0,
        specFiles: [specFile],
        resultsDir: path.join(tmpDir, 'out'),
        updateSnapshots: false,
      });

      assert.equal(res.status, 0, res.stderr);
      const results = parseTestResults(res.stdout);
      assert.equal(results.length, 2);

      assert.equal(results[0].title, 'uses project retries and timeout');
      assert.equal(results[0].status, 'passed', String(results[0].errorMessage ?? ''));
      assert.equal(results[0].retry, 2);

      assert.equal(results[1].title, 'fails on first attempt with configured timeout');
      assert.equal(results[1].status, 'failed');
      assert.equal(results[1].retry, 0);
      assert.match(String(results[1].errorMessage), /fail-once-only/);
    } finally {
      await daemon.close();
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  it('executes array globalSetup/globalTeardown in order and returned teardowns in reverse order', async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-t2-hooks-'));
    const logPath = path.join(tmpDir, 'order.log');

    try {
      const s1 = path.join(tmpDir, 'setup1.mjs');
      const s2 = path.join(tmpDir, 'setup2.mjs');
      const t1 = path.join(tmpDir, 'teardown1.mjs');
      const t2 = path.join(tmpDir, 'teardown2.mjs');
      const logJson = JSON.stringify(logPath);

      fs.writeFileSync(
        s1,
        `import fs from 'node:fs';
export default async function() {
  fs.appendFileSync(${logJson}, 'setup1\\n');
  return async () => { fs.appendFileSync(${logJson}, 'ret1\\n'); };
}
`
      );
      fs.writeFileSync(
        s2,
        `import fs from 'node:fs';
export default async function() {
  fs.appendFileSync(${logJson}, 'setup2\\n');
  return async () => { fs.appendFileSync(${logJson}, 'ret2\\n'); };
}
`
      );
      fs.writeFileSync(
        t1,
        `import fs from 'node:fs';
export default async function() {
  fs.appendFileSync(${logJson}, 'teardown1\\n');
}
`
      );
      fs.writeFileSync(
        t2,
        `import fs from 'node:fs';
export default async function() {
  fs.appendFileSync(${logJson}, 'teardown2\\n');
}
`
      );

      const res = await runWorker(
        {
          socketPath: path.join(tmpDir, 'unused.sock'),
          specFiles: [],
          resultsDir: path.join(tmpDir, 'out'),
          retries: 0,
          updateSnapshots: false,
          globalHooks: {
            setup: [s1, s2],
            teardown: [t1, t2],
          },
        },
        { closeStdinOnReady: true }
      );

      assert.equal(res.status, 0, `globalHooks failed:\nstdout:\n${res.stdout}\nstderr:\n${res.stderr}`);
      const order = fs.readFileSync(logPath, 'utf8').trim().split('\n');
      assert.deepEqual(order, ['setup1', 'setup2', 'ret2', 'ret1', 'teardown1', 'teardown2']);
    } finally {
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });
});
