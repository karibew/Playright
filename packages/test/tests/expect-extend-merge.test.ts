import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { describe, it } from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';
import {
  expect,
  mergeExpects,
  mergeTests,
  test,
} from '../src/index.ts';
import {
  setActiveExpectContext,
  type ActiveExpectContext,
} from '../src/expect.ts';
import {
  resetRegistry,
  type RegisteredFixture,
} from '../src/runner.ts';

function makeExpectContext(overrides: Partial<ActiveExpectContext> = {}): ActiveExpectContext {
  return {
    testInfo: {
      title: 'unit test',
      titlePath: ['unit test'],
      file: 'unit.spec.ts',
      line: 1,
      column: 1,
      retry: 0,
      timeout: 30_000,
      outputDir: '/tmp',
      project: { name: 'chromium', use: {} },
      attachments: [],
      annotations: [],
      attach: async () => {},
      outputPath: (...p: string[]) => p.join('/'),
    },
    engine: 'chromium',
    updateSnapshots: false,
    defaultExpectTimeout: 5000,
    snapshotDir: '__screenshots__',
    softErrors: [],
    ...overrides,
  };
}

function collectFixtureChain(def: RegisteredFixture | undefined): RegisteredFixture[] {
  const layers: RegisteredFixture[] = [];
  for (let cur = def; cur; cur = cur.parent) {
    layers.unshift(cur);
  }
  return layers;
}

describe('expect.extend()', () => {
  it('supports sync custom matchers, .not, and does not mutate base expect', () => {
    let messageCalls = 0;
    const customExpect = expect.extend({
      toBeEven(received: number) {
        const pass = typeof received === 'number' && received % 2 === 0;
        return {
          pass,
          message: () => {
            messageCalls++;
            return `expected ${received} ${this.isNot ? 'not ' : ''}to be even`;
          },
        };
      },
    });

    // Base expect is not mutated
    assert.equal('toBeEven' in expect(4), false);

    // Sync return value is undefined (not a Promise)
    const ret = customExpect(4).toBeEven();
    assert.equal(ret, undefined);
    assert.equal(messageCalls, 0);

    customExpect(3).not.toBeEven();
    assert.equal(messageCalls, 0);

    customExpect(4).not.not.toBeEven();
    assert.equal(messageCalls, 0);

    assert.throws(() => customExpect(3).toBeEven(), /expected 3 to be even/);
    assert.equal(messageCalls, 1);

    assert.throws(() => customExpect(4).not.toBeEven(), /expected 4 not to be even/);
    assert.equal(messageCalls, 2);

    // Built-in matchers still work
    customExpect(4).toBe(4);
    customExpect({ a: 1 }).toEqual({ a: customExpect.any(Number) });
  });

  it('supports async custom matchers and .not', async () => {
    const customExpect = expect.extend({
      async toResolveTo(received: Promise<unknown>, expected: unknown) {
        const val = await received;
        const pass = this.equals(val, expected);
        return {
          pass,
          expected,
          actual: val,
          message: () =>
            `${this.utils.matcherHint('toResolveTo', undefined, undefined, { isNot: this.isNot })}\n` +
            `Expected: ${this.utils.printExpected(expected)}\n` +
            `Received: ${this.utils.printReceived(val)}`,
        };
      },
    });

    const p = customExpect(Promise.resolve({ ok: true })).toResolveTo({ ok: true });
    assert.equal(typeof (p as Promise<void>)?.then, 'function');
    await p;

    await customExpect(Promise.resolve(1)).not.toResolveTo(2);

    await assert.rejects(
      () => customExpect(Promise.resolve(1)).toResolveTo(2),
      /expect\(received\)\.toResolveTo\(expected\)\nExpected: 2\nReceived: 1/
    );

    await assert.rejects(
      () => customExpect(Promise.resolve(2)).not.toResolveTo(2),
      /expect\(received\)\.not\.toResolveTo\(expected\)/
    );
  });

  it('provides full ExpectMatcherState (isNot, promise, timeout, equals, utils)', () => {
    const ctx = makeExpectContext({ defaultExpectTimeout: 1234 });
    setActiveExpectContext(ctx);
    try {
      const customExpect = expect.extend({
        toInspectState(received: unknown, expected: unknown) {
          assert.equal(this.promise, '');
          assert.equal(this.timeout, 1234);
          assert.equal(this.equals({ a: 1 }, { a: expect.any(Number) }), true);
          assert.equal(this.equals({ a: 1, b: undefined }, { a: 1 }, undefined, false), true);
          assert.equal(this.equals({ a: 1, b: undefined }, { a: 1 }, undefined, true), false);
          assert.equal(
            this.utils.matcherHint('.toInspectState', 'val', 'exp', {
              isNot: this.isNot,
              secondArgument: 'opts',
              comment: 'check',
            }),
            `expect(val).${this.isNot ? 'not.' : ''}toInspectState(exp, opts) // check`
          );
          assert.equal(this.utils.printReceived('hi'), '"hi"');
          assert.equal(this.utils.printExpected(42), '42');
          assert.equal(this.utils.stringify([1, 2]), '[1,2]');
          assert.equal(this.utils.pluralize('item', 1), '1 item');
          assert.equal(this.utils.pluralize('item', 3), '3 items');
          assert.equal(this.utils.EXPECTED_COLOR('x'), 'x');
          return {
            pass: this.equals(received, expected),
            expected,
            actual: received,
            message: () => this.utils.printDiffOrStringify(expected, received),
          };
        },
      });

      customExpect({ x: 1 }).toInspectState({ x: 1 });
      customExpect({ x: 1 }).not.toInspectState({ x: 2 });

      assert.throws(
        () => customExpect({ x: 1 }).toInspectState({ x: 2 }),
        /Expected: \{"x":2\}\nReceived: \{"x":1\}/
      );
      assert.equal(ctx.lastExpected, '{"x":2}');
      assert.equal(ctx.lastActual, '{"x":1}');
    } finally {
      setActiveExpectContext(null);
    }
  });

  it('supports chaining extend() and overriding matchers without mutating prior instances', () => {
    const e1 = expect.extend({
      toBeFoo(received: unknown) {
        return { pass: received === 'foo', message: () => 'not foo' };
      },
    });
    const e2 = e1.extend({
      toBeBar(received: unknown) {
        return { pass: received === 'bar', message: () => 'not bar' };
      },
    });
    const e3 = e2.extend({
      toBeFoo(received: unknown) {
        return { pass: received === 'FOO', message: () => 'not FOO' };
      },
      toBe(received: unknown, expected: unknown) {
        return {
          pass: String(received) === String(expected),
          message: () => 'custom toBe failed',
        };
      },
    });

    assert.equal('toBeBar' in e1('bar'), false);
    e1('foo').toBeFoo();
    e2('foo').toBeFoo();
    e2('bar').toBeBar();
    e3('FOO').toBeFoo();
    assert.throws(() => e3('foo').toBeFoo(), /not FOO/);
    // e3 overrode built-in toBe, e2 still has strict built-in toBe
    e3(1).toBe('1');
    assert.throws(() => e2(1).toBe('1'));
  });

  it('works with custom failure messages, expect.soft, and expect.poll', async () => {
    const customExpect = expect.extend({
      toBeDivisibleBy(received: number, divisor: number) {
        return {
          pass: received % divisor === 0,
          message: () => `${received} is not divisible by ${divisor}`,
        };
      },
      async toAsyncMatch(received: number, target: number) {
        await Promise.resolve();
        return {
          pass: received === target,
          message: () => `async ${received} !== ${target}`,
        };
      },
    });

    // Custom message prefix (string and object form)
    assert.throws(
      () => customExpect(5, 'must divide').toBeDivisibleBy(2),
      { message: /^must divide\n\n5 is not divisible by 2$/ }
    );
    await assert.rejects(
      () => customExpect(5, { message: 'async check' }).toAsyncMatch(6),
      { message: /^async check\n\nasync 5 !== 6$/ }
    );

    // expect.soft (sync + async)
    const ctx = makeExpectContext();
    setActiveExpectContext(ctx);
    try {
      customExpect.soft(5, 'soft sync').toBeDivisibleBy(2);
      await customExpect.soft(5, 'soft async').toAsyncMatch(6);
      assert.equal(ctx.softErrors?.length, 2);
      assert.match(ctx.softErrors![0].message, /soft sync\n\n5 is not divisible by 2/);
      assert.match(ctx.softErrors![1].message, /soft async\n\nasync 5 !== 6/);
    } finally {
      setActiveExpectContext(null);
    }

    // expect.poll with sync custom matcher
    let n = 1;
    await customExpect.poll(() => ++n, { timeout: 1000, intervals: [10] }).toBeDivisibleBy(3);
    assert.equal(n, 3);

    // expect.poll with async custom matcher
    let m = 0;
    await customExpect.poll(() => ++m, { timeout: 1000, intervals: [10] }).toAsyncMatch(3);
    assert.equal(m, 3);

    // expect.poll with .not
    let k = 2;
    await customExpect.poll(() => ++k, { timeout: 1000, intervals: [10] }).not.toBeDivisibleBy(2);
    assert.equal(k, 3);

    // expect.poll timeout failure
    await assert.rejects(
      () => customExpect.poll(() => 5, { timeout: 30, intervals: [10] }).toBeDivisibleBy(2),
      /5 is not divisible by 2/
    );

    // expect.soft.poll records error instead of throwing
    const softCtx = makeExpectContext();
    setActiveExpectContext(softCtx);
    try {
      await customExpect.soft.poll(() => 5, { timeout: 30, intervals: [10] }).toBeDivisibleBy(2);
      assert.equal(softCtx.softErrors?.length, 1);
      assert.match(softCtx.softErrors![0].message, /5 is not divisible by 2/);
    } finally {
      setActiveExpectContext(null);
    }
  });

  it('attaches custom matchers to Locator-like and Page-like targets', async () => {
    const fakeLocator = {
      _apiName: 'Locator',
      client: {},
      sessionId: 's1',
      chain: [],
      describe: () => 'locator("#amount")',
    };
    const fakePage = {
      _apiName: 'Page',
      client: {},
      sessionId: 's1',
    };

    const customExpect = expect.extend({
      async toHaveTag(received: { _apiName?: string }, tag: string) {
        return {
          pass: received?._apiName === tag,
          message: () => `expected tag ${tag}, got ${received?._apiName}`,
        };
      },
    });

    await customExpect(fakeLocator as never).toHaveTag('Locator');
    await customExpect(fakeLocator as never).not.toHaveTag('Page');
    await customExpect(fakePage as never).toHaveTag('Page');
    await customExpect(fakePage as never).not.toHaveTag('Locator');

    await assert.rejects(
      () => customExpect(fakeLocator as never).toHaveTag('Page'),
      /expected tag Page, got Locator/
    );
  });

  it('propagates unhandled exceptions from custom matchers even under .not', async () => {
    const customExpect = expect.extend({
      toBoom() {
        throw new Error('sync boom');
      },
      async toAsyncBoom() {
        throw new Error('async boom');
      },
    });

    assert.throws(() => customExpect(1).toBoom(), /sync boom/);
    assert.throws(() => customExpect(1).not.toBoom(), /sync boom/);
    await assert.rejects(() => customExpect(1).toAsyncBoom(), /async boom/);
    await assert.rejects(() => customExpect(1).not.toAsyncBoom(), /async boom/);
  });

  it('expect.soft captures errors thrown by result.message() in sync and async matchers', async () => {
    const customExpect = expect.extend({
      toFailWithBadMessage() {
        return {
          pass: false,
          message: () => {
            throw new Error('sync message boom');
          },
        };
      },
      async toAsyncFailWithBadMessage() {
        return {
          pass: false,
          message: () => {
            throw new Error('async message boom');
          },
        };
      },
    });

    const ctx = makeExpectContext();
    setActiveExpectContext(ctx);
    try {
      customExpect.soft(1).toFailWithBadMessage();
      await customExpect.soft(1).toAsyncFailWithBadMessage();
      assert.equal(ctx.softErrors?.length, 2);
      assert.match(ctx.softErrors![0].message, /sync message boom/);
      assert.match(ctx.softErrors![1].message, /async message boom/);
    } finally {
      setActiveExpectContext(null);
    }
  });
});

describe('mergeExpects()', () => {
  it('merges matchers from multiple extended expects left-to-right without mutating inputs', async () => {
    const dbExpect = expect.extend({
      toBeValidId(received: string) {
        return { pass: /^id_\d+$/.test(received), message: () => `invalid id: ${received}` };
      },
      toHaveStatus(received: string, status: string) {
        return { pass: received === `db:${status}`, message: () => `db status mismatch` };
      },
    });

    const a11yExpect = expect.extend({
      async toBeAccessible(received: { a11y: boolean }) {
        return { pass: !!received.a11y, message: () => 'not accessible' };
      },
      toHaveStatus(received: string, status: string) {
        return { pass: received === `a11y:${status}`, message: () => `a11y status mismatch` };
      },
    });

    const merged = mergeExpects(dbExpect, a11yExpect);

    merged('id_42').toBeValidId();
    await merged({ a11y: true }).toBeAccessible();
    // Later expect overrides earlier on collision
    merged('a11y:ok').toHaveStatus('ok');
    assert.throws(() => merged('db:ok').toHaveStatus('ok'), /a11y status mismatch/);

    // Original expects are untouched
    dbExpect('db:ok').toHaveStatus('ok');
    assert.equal('toBeAccessible' in dbExpect({ a11y: true }), false);
    assert.equal('toBeValidId' in a11yExpect('id_1'), false);

    // Chaining .extend() and nested mergeExpects()
    const extraExpect = expect.extend({
      toBePositive(received: number) {
        return { pass: received > 0, message: () => 'not positive' };
      },
    });
    const merged2 = mergeExpects(merged, extraExpect).extend({
      toBeZero(received: number) {
        return { pass: received === 0, message: () => 'not zero' };
      },
    });
    merged2('id_1').toBeValidId();
    merged2(5).toBePositive();
    merged2(0).toBeZero();
    await merged2({ a11y: true }).toBeAccessible();

    // 0 arguments returns a valid expect
    const emptyMerged = mergeExpects();
    emptyMerged(1).toBe(1);
    emptyMerged([1, 2]).toEqual(emptyMerged.arrayContaining([2]));
  });
});

describe('mergeTests() and test.mergeTests()', () => {
  it('merges disjoint custom fixtures without mutating inputs', () => {
    const dbTest = test.extend<{ db: string }>({
      db: async ({}, use) => {
        await use('pg');
      },
    });
    const authTest = test.extend<{ user: string }>({
      user: async ({}, use) => {
        await use('alice');
      },
    });

    const merged = mergeTests(dbTest, authTest);

    const reg = resetRegistry('merged.spec.ts');
    merged('uses both fixtures', async ({ db, user }) => {
      void db;
      void user;
    });
    dbTest('uses db only', async ({ db }) => {
      void db;
    });
    authTest('uses auth only', async ({ user }) => {
      void user;
    });

    assert.equal(reg.tests.length, 3);
    assert.deepEqual(Object.keys(reg.tests[0].customFixtures).sort(), ['db', 'user']);
    assert.deepEqual(Object.keys(reg.tests[1].customFixtures), ['db']);
    assert.deepEqual(Object.keys(reg.tests[2].customFixtures), ['user']);
  });

  it('chains independent overrides of the same fixture in merge order without mutating inputs', async () => {
    const order: string[] = [];
    const t1 = test.extend({
      page: async ({ page }, use) => {
        order.push('t1:setup');
        await use(page);
        order.push('t1:teardown');
      },
    });
    const t2 = test.extend({
      page: async ({ page }, use) => {
        order.push('t2:setup');
        await use(page);
        order.push('t2:teardown');
      },
    });

    const merged = mergeTests(t1, t2);
    const reg = resetRegistry('chain.spec.ts');
    merged('chained page', async ({ page }) => {
      void page;
    });
    t1('t1 page', async ({ page }) => {
      void page;
    });
    t2('t2 page', async ({ page }) => {
      void page;
    });

    const mergedChain = collectFixtureChain(reg.tests[0].customFixtures.page);
    const t1Chain = collectFixtureChain(reg.tests[1].customFixtures.page);
    const t2Chain = collectFixtureChain(reg.tests[2].customFixtures.page);

    assert.equal(mergedChain.length, 2);
    assert.equal(t1Chain.length, 1);
    assert.equal(t2Chain.length, 1);

    // Simulate worker.ts executing the layers in order
    const runLayers = async (idx: number): Promise<void> => {
      if (idx >= mergedChain.length) {
        order.push('test');
        return;
      }
      await mergedChain[idx].fn!({ page: {} }, async () => {
        await runLayers(idx + 1);
      }, {} as never);
    };
    await runLayers(0);

    assert.deepEqual(order, ['t1:setup', 't2:setup', 'test', 't2:teardown', 't1:teardown']);
  });

  it('deduplicates diamond-inherited fixtures and shared override ancestors', () => {
    const common = test.extend<{ shared: string }>({
      shared: async ({}, use) => {
        await use('common');
      },
      page: async ({ page }, use) => {
        await use(page);
      },
    });

    const t1 = common.extend<{ a: number }>({
      a: async ({}, use) => {
        await use(1);
      },
      page: async ({ page }, use) => {
        await use(page);
      },
    });

    const t2 = common.extend<{ b: number }>({
      b: async ({}, use) => {
        await use(2);
      },
      page: async ({ page }, use) => {
        await use(page);
      },
    });

    const t3 = common.extend<{ c: number }>({
      c: async ({}, use) => {
        await use(3);
      },
      page: async ({ page }, use) => {
        await use(page);
      },
    });

    const m1 = mergeTests(t1, t2);
    const m2 = mergeTests(m1, t3);
    const idempotent = mergeTests(t1, t1);

    const reg = resetRegistry('diamond.spec.ts');
    m1('m1', () => {});
    m2('m2', () => {});
    idempotent('idempotent', () => {});

    // shared should only appear once (no parent)
    assert.equal(collectFixtureChain(reg.tests[0].customFixtures.shared).length, 1);
    assert.equal(collectFixtureChain(reg.tests[1].customFixtures.shared).length, 1);

    // page: common -> t1 -> t2 (3 layers, not 4!)
    assert.equal(collectFixtureChain(reg.tests[0].customFixtures.page).length, 3);
    // page: common -> t1 -> t2 -> t3 (4 layers, not 6!)
    assert.equal(collectFixtureChain(reg.tests[1].customFixtures.page).length, 4);
    // idempotent: common -> t1 (2 layers)
    assert.equal(collectFixtureChain(reg.tests[2].customFixtures.page).length, 2);
  });

  it('preserves option fixtures, auto fixtures, modifiers, and test.mergeTests alias', () => {
    const t1 = test.extend<{ env: string; logger: void }>({
      env: ['dev', { option: true }],
      logger: [
        async ({}, use) => {
          await use(undefined);
        },
        { auto: true },
      ],
    });
    const t2 = test.extend<{ env: string; feature: boolean }>({
      env: ['prod', { option: true }],
      feature: [true, { option: true }],
    });

    const merged = test.mergeTests(t1, t2);
    const extended = merged.extend<{ extra: string }>({
      extra: async ({}, use) => {
        await use('x');
      },
    });

    const reg = resetRegistry('options.spec.ts');
    merged.skip('skipped merged', () => {});
    extended('extended after merge', () => {});
    mergeTests()('empty merge', () => {});

    assert.equal(reg.tests[0].skip, true);
    assert.equal(reg.tests[0].customFixtures.env.isOption, true);
    assert.equal(reg.tests[0].customFixtures.env.optionDefault, 'prod');
    assert.equal(reg.tests[0].customFixtures.feature.optionDefault, true);
    assert.equal(reg.tests[0].customFixtures.logger.auto, true);

    assert.deepEqual(
      Object.keys(reg.tests[1].customFixtures).sort(),
      ['env', 'extra', 'feature', 'logger']
    );
    assert.deepEqual(Object.keys(reg.tests[2].customFixtures), []);
  });

  it('does not clobber overridden option or option-to-fn fixtures in diamond merges', () => {
    const base = test.extend<{ apiUrl: string }>({
      apiUrl: ['dev', { option: true }],
    });
    const t1Opt = base.extend<{ apiUrl: string }>({
      apiUrl: ['staging', { option: true }],
    });
    const t1Fn = base.extend({
      apiUrl: async ({}, use) => {
        await use('computed');
      },
    });
    const t2 = base.extend<{ auth: string }>({
      auth: async ({}, use) => {
        await use('token');
      },
    });

    const mergedOpt = mergeTests(t1Opt, t2);
    const mergedFn = mergeTests(t1Fn, t2);
    const mergedReversed = mergeTests(t2, t1Opt);

    const reg = resetRegistry('diamond-option.spec.ts');
    mergedOpt('mergedOpt', () => {});
    mergedFn('mergedFn', () => {});
    mergedReversed('mergedReversed', () => {});

    assert.equal(reg.tests[0].customFixtures.apiUrl.isOption, true);
    assert.equal(reg.tests[0].customFixtures.apiUrl.optionDefault, 'staging');
    assert.equal(reg.tests[1].customFixtures.apiUrl.isOption, false);
    assert.equal(typeof reg.tests[1].customFixtures.apiUrl.fn, 'function');
    assert.equal(
      collectFixtureChain(reg.tests[1].customFixtures.apiUrl).filter((l) => l.fn).length,
      1
    );
    assert.equal(reg.tests[2].customFixtures.apiUrl.isOption, true);
    assert.equal(reg.tests[2].customFixtures.apiUrl.optionDefault, 'staging');
  });

  it('built dist/index.js exports expect.extend, mergeExpects, mergeTests, and test.mergeTests', async () => {
    const dist = await import('../dist/index.js');
    assert.equal(typeof dist.expect.extend, 'function');
    assert.equal(typeof dist.mergeExpects, 'function');
    assert.equal(typeof dist.mergeTests, 'function');
    assert.equal(typeof dist.test.mergeTests, 'function');

    const e1 = dist.expect.extend({
      toBeTen(received: number) {
        return { pass: received === 10, message: () => `not 10: ${received}` };
      },
    });
    const e2 = dist.expect.extend({
      toBeTwenty(received: number) {
        return { pass: received === 20, message: () => `not 20: ${received}` };
      },
    });
    const mergedExpect = dist.mergeExpects(e1, e2);
    mergedExpect(10).toBeTen();
    mergedExpect(20).toBeTwenty();
    assert.throws(() => mergedExpect(5).toBeTen(), /not 10: 5/);

    const t1 = dist.test.extend<{ a: string }>({
      a: async ({}, use) => use('a'),
    });
    const t2 = dist.test.extend<{ b: number }>({
      b: async ({}, use) => use(2),
    });
    const mergedTest = dist.mergeTests(t1, t2);
    const reg = resetRegistry('dist-smoke.spec.ts');
    mergedTest('dist merged', () => {});
    assert.deepEqual(Object.keys(reg.tests[0].customFixtures).sort(), ['a', 'b']);
  });

  it('ignores a custom matcher named "not" so the .not getter stays intact', async () => {
    const ext = expect.extend({
      not() {
        return { pass: false, message: () => 'custom not should be ignored' };
      },
      toBeOk(received: unknown) {
        return { pass: received === 'ok', message: () => `not ok: ${received}` };
      },
    });
    ext('nope').not.toBeOk();
    await ext.poll(() => 'nope', { timeout: 200 }).not.toBeOk();
  });

  it('worker resolves mixed fn-to-option and option-to-fn fixture overrides', async () => {
    const __dirname = path.dirname(fileURLToPath(import.meta.url));
    const pkgRoot = path.resolve(__dirname, '..');
    const distIndexUrl = JSON.stringify(pathToFileURL(path.join(pkgRoot, 'dist', 'index.js')).href);
    const distWorkerJs = path.join(pkgRoot, 'dist', 'worker.js');
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-mixed-fix-'));
    const specPath = path.join(tmpDir, 'mixed.spec.mjs');

    fs.writeFileSync(
      specPath,
      `import { test, expect } from ${distIndexUrl};

let fnRan = false;
const fnOverriddenByOpt = test
  .extend({
    f: async ({}, use) => {
      fnRan = true;
      await use('fn');
    },
  })
  .extend({
    f: ['opt', { option: true }],
  });

fnOverriddenByOpt('fn overridden by option uses option default without running old fn', ({ f }) => {
  expect(f).toBe('opt');
  expect(fnRan).toBe(false);
});

fnOverriddenByOpt.describe('fn overridden by option with test.use', () => {
  fnOverriddenByOpt.use({ f: 'custom-opt' });
  fnOverriddenByOpt('receives test.use value', ({ f }) => {
    expect(f).toBe('custom-opt');
    expect(fnRan).toBe(false);
  });
});

const optOverriddenByFn = test
  .extend({
    opt: ['default', { option: true }],
  })
  .extend({
    opt: async ({ opt }, use) => {
      await use(opt + '-1');
    },
  });

optOverriddenByFn('option overridden by fn seeds default option value', ({ opt }) => {
  expect(opt).toBe('default-1');
});

optOverriddenByFn.describe('option overridden by fn with test.use', () => {
  optOverriddenByFn.use({ opt: 'configured' });
  optOverriddenByFn('seeds test.use option value', ({ opt }) => {
    expect(opt).toBe('configured-1');
  });
});
`,
      'utf8'
    );

    const sockPath = path.join(tmpDir, 'mock.sock');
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
    await new Promise<void>((resolve) => server.listen(sockPath, resolve));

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
        .filter((line) => line.startsWith('__PR_EVENT__:'))
        .map((line) => JSON.parse(line.slice('__PR_EVENT__:'.length)))
        .filter((ev) => ev.type === 'test_result');
      assert.equal(results.length, 4, `expected 4 test_result events, got:\n${res.stdout}`);
      for (const r of results) {
        assert.equal(r.status, 'passed', `test failed: ${r.title}: ${r.errorMessage ?? ''}`);
      }
    } finally {
      server.close();
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });
});
