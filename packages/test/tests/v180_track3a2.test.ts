import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { assertSupportedOptions } from '../src/optionGuard.ts';
import { buildScreenshotQuery, LocatorImpl, MAX_SCREENSHOT_STYLE_BYTES } from '../src/locator.ts';
import { expect, setActiveExpectContext } from '../src/expect.ts';
import { PAGE_BRAND } from '../src/utils.ts';

test('T3A-2 optionGuard accepts all new navigation, locator, and screenshot options and rejects unknown keys', () => {
  assertSupportedOptions('page.goto', { referer: 'https://ref.example', waitUntil: 'load', timeout: 5000 });
  assertSupportedOptions('frame.goto', { referer: 'https://ref.example', waitUntil: 'load', timeout: 5000 });
  assertSupportedOptions('locator.fill', { force: true, noWaitAfter: true, timeout: 1000 });
  assertSupportedOptions('locator.selectOption', { force: true, noWaitAfter: true, timeout: 1000 });
  assertSupportedOptions('locator.setInputFiles', { noWaitAfter: true, timeout: 1000 });
  assertSupportedOptions('locator.click', { delay: 120, force: true });
  assertSupportedOptions('locator.dblclick', { delay: 80, force: true });
  assertSupportedOptions('locator.dragTo', {
    force: true,
    noWaitAfter: true,
    sourcePosition: { x: 5, y: 10 },
    targetPosition: { x: 15, y: 20 },
    trial: true,
    timeout: 1000,
  });
  assertSupportedOptions('page.screenshot', { style: 'body { opacity: 0.5; }' });
  assertSupportedOptions('locator.screenshot', { style: 'div { color: red; }' });
  assertSupportedOptions('expect.toHaveScreenshot', {
    clip: { x: 0, y: 0, width: 100, height: 80 },
    stylePath: ['a.css', 'b.css'],
    omitBackground: true,
    maskColor: '#00ff00',
    caret: 'hide',
    scale: 'css',
    timeout: 2500,
  });

  assert.throws(
    () => assertSupportedOptions('page.goto', { bogusOpt: 1 }),
    /unsupported option "bogusOpt" in page\.goto\(\)/
  );
  assert.throws(
    () => assertSupportedOptions('expect.toHaveScreenshot', { bogusOpt: 1 }),
    /unsupported option "bogusOpt" in expect\.toHaveScreenshot\(\)/
  );
});

test('T3A-2 buildScreenshotQuery validates style <= 1 MiB and emits style in RPC payload', () => {
  const q = buildScreenshotQuery({ style: '#box { background: green; }' });
  assert.equal(q.style, '#box { background: green; }');

  assert.throws(
    () => buildScreenshotQuery({ style: 'a'.repeat(MAX_SCREENSHOT_STYLE_BYTES + 1) }),
    /exceeds maximum size/
  );
});

test('T3A-2 Locator action payloads wire delay_ms, force, noWaitAfter, sourcePosition, targetPosition, trial', async () => {
  const sent: Array<{ cmd: string; args: Record<string, unknown> }> = [];
  const fakeClient = {
    async send(_sid: string, cmd: string, args: Record<string, unknown>) {
      sent.push({ cmd, args });
      return { data: { payload: [] } };
    },
  };
  const loc = new LocatorImpl(fakeClient as any, 'sess-1', [{ kind: 'css', selector: '#a' }]);
  const dst = new LocatorImpl(fakeClient as any, 'sess-1', [{ kind: 'css', selector: '#b' }]);

  await loc.click({ delay: 120 });
  await loc.dblclick({ delay: 75 });
  await loc.fill('hello', { force: true, noWaitAfter: true });
  await loc.selectOption('opt1', { force: true, noWaitAfter: true });
  await loc.dragTo(dst, {
    sourcePosition: { x: 10, y: 12 },
    targetPosition: { x: 20, y: 24 },
    trial: true,
    noWaitAfter: true,
  });

  assert.equal((sent[0].args.action as any).delay_ms, 120);
  assert.equal((sent[1].args.action as any).delay_ms, 75);
  assert.equal((sent[1].args.action as any).click_count, 2);
  assert.equal((sent[2].args.action as any).force, true);
  assert.equal(sent[2].args.settle_mode, 'none');
  assert.equal((sent[3].args.action as any).force, true);
  assert.equal(sent[3].args.settle_mode, 'none');
  assert.deepEqual((sent[4].args.action as any).source_position, { x: 10, y: 12 });
  assert.deepEqual((sent[4].args.action as any).target_position, { x: 20, y: 24 });
  assert.equal((sent[4].args.action as any).trial, true);
  assert.equal(sent[4].args.settle_mode, 'none');
});

test('T3A-2 toHaveScreenshot stylePath validation (regular file, symlink, >1 MiB) and retry polling loop', async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-t3a2-unit-'));
  try {
    const css1 = path.join(tmpDir, 'one.css');
    const css2 = path.join(tmpDir, 'two.css');
    const linkCss = path.join(tmpDir, 'link.css');
    const bigCss = path.join(tmpDir, 'big.css');
    fs.writeFileSync(css1, 'body { background: blue; }');
    fs.writeFileSync(css2, '#box { opacity: 1; }');
    fs.symlinkSync(css1, linkCss);
    fs.writeFileSync(bigCss, '/* ' + 'x'.repeat(MAX_SCREENSHOT_STYLE_BYTES + 16) + ' */');

    let calls = 0;
    let lastArgs: Record<string, unknown> | null = null;
    let failCount = 2;
    let failMessage = 'Screenshot mismatch: 12 pixels differ from baseline';
    const fakeClient = {
      async send(_sid: string, _cmd: string, args: Record<string, unknown>) {
        calls++;
        lastArgs = args;
        if (calls <= failCount) {
          const err: any = new Error(failMessage);
          err.name = 'PlayRightRpcError';
          err.code = 'VISUAL_DIFF_FAILED';
          err.retryable = false;
          throw err;
        }
        return { data: { payload: { message: 'matched' } } };
      },
    };
    const fakePage: any = {
      [PAGE_BRAND]: true,
      client: fakeClient,
      sessionId: 'sess-shot',
    };

    setActiveExpectContext({
      testInfo: { file: path.join(tmpDir, 'spec.ts'), titlePath: ['t'], outputDir: tmpDir } as any,
      engine: 'chromium',
      updateSnapshots: false,
      defaultExpectTimeout: 500,
      snapshotDir: '__screenshots__',
    });

    // Rejects symlink and >1 MiB BEFORE any RPC
    await assert.rejects(
      () => expect(fakePage).toHaveScreenshot('sym.png', { stylePath: linkCss }),
      /must be a regular file/
    );
    await assert.rejects(
      () => expect(fakePage).toHaveScreenshot('dir.png', { stylePath: tmpDir }),
      /must be a regular file/
    );
    await assert.rejects(
      () => expect(fakePage).toHaveScreenshot('big.png', { stylePath: bigCss }),
      /exceeds maximum total size/
    );
    assert.equal(calls, 0, 'invalid stylePath must fail before RPC');

    // Polls until match succeeds on attempt 3 and sends merged CSS + .png baseline for omitBackground
    await expect(fakePage).toHaveScreenshot('ok.png', {
      clip: { x: 1, y: 2, width: 50, height: 40 },
      stylePath: [css1, css2],
      omitBackground: true,
      maskColor: '#00ff00',
      caret: 'initial',
      scale: 'css',
      timeout: 2000,
    });
    assert.equal(calls, 3);
    assert.equal(lastArgs?.style, 'body { background: blue; }\n#box { opacity: 1; }');
    assert.equal(lastArgs?.omit_background, true);
    assert.match(String(lastArgs?.baseline_path), /chromium-ok\.png$/);
    assert.deepEqual(lastArgs?.clip, { x: 1, y: 2, width: 50, height: 40 });
    assert.equal(lastArgs?.mask_color, '#00ff00');
    assert.equal(lastArgs?.caret, 'initial');
    assert.equal(lastArgs?.scale, 'css');

    // First-run missing baseline MUST NOT retry
    calls = 0;
    failCount = 10;
    failMessage = "A snapshot doesn't exist at /tmp/foo.webp, writing actual.";
    await assert.rejects(
      () => expect(fakePage).toHaveScreenshot('first.png', { timeout: 2000 }),
      /A snapshot doesn't exist at/
    );
    assert.equal(calls, 1, 'first-run missing baseline must not retry');
  } finally {
    setActiveExpectContext(null);
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});
