import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { expect } from '../src/expect.ts';
import { fixtureParamNames, hookLocation, resetRegistry, test, validateFixtureSignatures } from '../src/runner.ts';

describe('fixture registration', () => {
  it('finds top-level dependencies across nested patterns, comments and quoted defaults', () => {
    const fn = ({ a: [item], /* , } */ b: { child }, c = '},d' }) => [item, child, c];
    assert.deepEqual(fixtureParamNames(fn), ['a', 'b', 'c']);
  });

  it('collects all invalid signatures and points to the declaring test', () => {
    const reg = resetRegistry(import.meta.filename);
    const custom = test.extend<{ foo: number }>({
      foo: async ({ ...props }, use) => use(1),
    });
    custom('bad parameter', function (bag) {});
    custom('rest parameter', ({ ...all }) => {});
    // @ts-expect-error Deliberately unknown test parameter.
    custom('unknown parameter', ({ missing }) => {});
    const messages = validateFixtureSignatures(reg);
    assert.equal(messages.length, 4);
    const text = messages.join('\n');
    assert.match(text, /Rest property "\.\.\.props"/);
    assert.match(text, /Rest property "\.\.\.all"/);
    assert.match(text, /First argument must use the object destructuring pattern: bag/);
    assert.match(text, /Test has unknown parameter "missing"/);
    assert.match(text, /runner-registration\.test\.ts:\d+/);
    assert.ok(text.includes("custom('unknown parameter'"));
  });

  it('inherits worker scope, isolates test.use fixture functions and keeps plain option values', () => {
    const reg = resetRegistry(import.meta.filename);
    const custom = test.extend<{ value: number }>({
      value: [async ({}, use) => use(1), { scope: 'worker' }],
    }).extend({ value: async ({ value }, use) => use(value + 1) });
    custom.describe('local', () => {
      custom.use({
        locale: 'fr',
        // @ts-expect-error Extra fixtures via test.use are a JS runtime API.
        logger: [async () => {}, { auto: 'all-hooks-included' }],
      });
      custom('inside', ({ value }) => {});
    });
    custom('outside', () => {});
    const [inside, outside] = reg.tests;
    assert.equal(inside.customFixtures.value.scope, 'worker');
    assert.equal(inside.customFixtures.logger.auto, 'all-hooks-included');
    assert.deepEqual(inside.useOptions, { locale: 'fr' });
    assert.equal(outside.customFixtures.logger, undefined);
    assert.deepEqual(validateFixtureSignatures(reg), []);
    assert.equal(custom.expect, expect);
  });

  it('includes later hooks in the right scope and keeps their source after a registry reset', () => {
    const reg = resetRegistry(import.meta.filename);
    const outer = () => {};
    const inner = () => {};
    test.describe('nested', () => {
      test('early', () => {});
      test.afterEach(inner);
    });
    test.afterEach(outer);
    test('sibling', () => {});
    assert.deepEqual(reg.tests[0].afterEachHooks, [inner, outer]);
    assert.deepEqual(reg.tests[1].afterEachHooks, [outer]);
    resetRegistry('next.spec.ts');
    assert.equal(hookLocation(inner)?.file, import.meta.filename);
    assert.equal(hookLocation(inner)?.column, 12);
  });
});

describe('worker dependency validation', () => {
  it('accepts empty metadata tuples and public option parameters', () => {
    const reg = resetRegistry(import.meta.filename);
    const custom = test.extend<{ label: string }>({
      label: [async ({ browserName }, use) => use(browserName), {}],
    });
    custom('known', ({ page, context, request, baseURL, label }) => {});
    // @ts-expect-error JS callers also pass Playwright options outside BuiltinFixtures.
    custom('public options', ({ headless, channel, launchOptions, actionTimeout, testIdAttribute, screenshot }) => {});
    const fixture = reg.tests[0].customFixtures.label;
    assert.equal(fixture.scope, 'test');
    assert.equal(fixture.isOption, false);
    assert.deepEqual(fixture.deps, ['browserName']);
    assert.deepEqual(validateFixtureSignatures(reg), []);
  });

  it('rejects worker captures of short-lived built-ins and unknown dependencies', () => {
    const reg = resetRegistry(import.meta.filename);
    const custom = test.extend<{ leak: number }>({
      // @ts-expect-error Deliberate misspelling in a fixture dependency.
      leak: [async ({ page, context, request, browzer }, use) => use(1), { scope: 'worker' }],
    });
    custom('unsafe', () => {});
    const errors = validateFixtureSignatures(reg);
    assert.equal(errors.length, 4);
    for (const key of ['page', 'context', 'request']) {
      assert.ok(errors.some(message => message.includes('cannot depend on a test fixture "' + key + '"')));
    }
    assert.ok(errors.some(message => message.includes('unknown parameter "browzer"')));
  });

  it('checks inherited worker dependencies against each branch of the fixture pool', () => {
    const reg = resetRegistry(import.meta.filename);
    const base = test.extend<{ seed: number; value: number }>({
      seed: [async ({ browser, browserName, playwright }, use) => use(1), { scope: 'worker' }],
      value: [async ({ seed }, use) => use(seed + 1), { scope: 'worker' }],
    });
    base('safe', () => {});
    base.extend({ seed: [async ({}, use) => use(2), { scope: 'test' }] })('unsafe', () => {});
    const errors = validateFixtureSignatures(reg);
    assert.equal(errors.length, 1);
    assert.match(errors[0], /worker fixture "value" cannot depend on a test fixture "seed"/);
  });
});
