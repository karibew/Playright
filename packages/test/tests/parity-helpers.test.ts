import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { expect, request, test } from '../src/index.ts';
import { selectorToSteps } from '../src/locator.ts';
import { resetRegistry } from '../src/runner.ts';
import { serializeEvaluateArg } from '../src/serializeArg.ts';

describe('serializeEvaluateArg', () => {
  const roundTrip = <T = unknown>(val: unknown): T =>
    new Function(`return (${serializeEvaluateArg(val)});`)() as T;

  it('preserves RegExp, Date, URL, Map, Set, BigInt, Uint8Array, Error, and special numbers', () => {
    const re = roundTrip<RegExp>(/[0-9a-f]{8}/gi);
    assert.ok(re instanceof RegExp);
    assert.equal(re.source, '[0-9a-f]{8}');
    assert.equal(re.flags, 'gi');

    const dt = roundTrip<Date>(new Date(1700000000000));
    assert.ok(dt instanceof Date);
    assert.equal(dt.getTime(), 1700000000000);

    const badDt = roundTrip<Date>(new Date('invalid'));
    assert.ok(badDt instanceof Date);
    assert.ok(Number.isNaN(badDt.getTime()));

    const u = roundTrip<URL>(new URL('https://example.com/a?b=1'));
    assert.ok(u instanceof URL);
    assert.equal(u.href, 'https://example.com/a?b=1');

    const m = roundTrip<Map<string, number>>(new Map([['a', 1], ['b', 2]]));
    assert.ok(m instanceof Map);
    assert.equal(m.get('b'), 2);

    const s = roundTrip<Set<string>>(new Set(['x', 'y']));
    assert.ok(s instanceof Set);
    assert.ok(s.has('y'));

    assert.equal(roundTrip<bigint>(9007199254740993n), 9007199254740993n);
    assert.ok(Object.is(roundTrip<number>(-0), -0));
    assert.ok(Number.isNaN(roundTrip<number>(NaN)));
    assert.equal(roundTrip<number>(Infinity), Infinity);
    assert.equal(roundTrip<number>(-Infinity), -Infinity);

    const bytes = roundTrip<Uint8Array>(new Uint8Array([1, 2, 255]));
    assert.ok(bytes instanceof Uint8Array);
    assert.deepEqual(Array.from(bytes), [1, 2, 255]);

    const err = roundTrip<Error>(new TypeError('boom'));
    assert.ok(err instanceof Error);
    assert.equal(err.name, 'TypeError');
    assert.equal(err.message, 'boom');
  });

  it('handles nested undefined, boxed primitives, cycles, __proto__, and script-safe escaping', () => {
    const obj = roundTrip<{ a: undefined; b: string; c: number; d: boolean }>({
      a: undefined,
      b: new String('hi') as unknown as string,
      c: new Number(42) as unknown as number,
      d: new Boolean(true) as unknown as boolean,
    });
    assert.equal('a' in obj, true);
    assert.equal(obj.a, undefined);
    assert.equal(obj.b, 'hi');
    assert.equal(obj.c, 42);
    assert.equal(obj.d, true);

    const cyclic: Record<string, unknown> = { ok: 1 };
    cyclic.self = cyclic;
    const rtCyclic = roundTrip<Record<string, unknown>>(cyclic);
    assert.equal(rtCyclic.ok, 1);
    assert.equal(rtCyclic.self, undefined);

    const protoObj = Object.defineProperty({}, '__proto__', {
      value: { polluted: true },
      enumerable: true,
    });
    const rtProto = roundTrip<Record<string, unknown>>(protoObj);
    assert.equal(Object.getPrototypeOf(rtProto), Object.prototype);
    assert.deepEqual(Object.getOwnPropertyDescriptor(rtProto, '__proto__')?.value, { polluted: true });

    const dangerous = '</script>\u2028\u2029';
    const serialized = serializeEvaluateArg(dangerous);
    assert.ok(!serialized.includes('</script>'));
    assert.ok(!serialized.includes('\u2028'));
    assert.equal(roundTrip<string>(dangerous), dangerous);
  });
});

describe('selectorToSteps', () => {
  it('parses >> chains, text=, regex text=, nth=, :nth-match, and attribute engines', () => {
    assert.deepEqual(selectorToSteps('form[name="mctForm"] >> text=Persistence Testing'), [
      { kind: 'css', selector: 'form[name="mctForm"]' },
      { kind: 'text', matcher: { match_kind: 'substring', value: 'Persistence Testing' }, exact: false },
    ]);

    assert.deepEqual(selectorToSteps('text=/hello\\s+world/i'), [
      { kind: 'text', matcher: { match_kind: 'regex', source: 'hello\\s+world', flags: 'i' }, exact: false },
    ]);

    assert.deepEqual(selectorToSteps(':nth-match(:text("Folder"), 2)'), [
      { kind: 'text', matcher: { match_kind: 'substring', value: 'Folder' }, exact: false },
      { kind: 'nth', index: 1 },
    ]);

    assert.deepEqual(selectorToSteps('div >> :nth-match(button, 3) >> span'), [
      { kind: 'css', selector: 'div' },
      { kind: 'css', selector: 'button' },
      { kind: 'nth', index: 2 },
      { kind: 'css', selector: 'span' },
    ]);

    assert.deepEqual(selectorToSteps('id=submit-btn'), [
      { kind: 'test_id', attribute: 'id', matcher: { match_kind: 'exact', value: 'submit-btn' } },
    ]);

    assert.deepEqual(selectorToSteps('data-testid="card-1"'), [
      { kind: 'test_id', attribute: 'data-testid', matcher: { match_kind: 'exact', value: 'card-1' } },
    ]);

    // Empty nth= should not silently become nth(0)
    assert.deepEqual(selectorToSteps('nth='), [{ kind: 'css', selector: 'nth=' }]);
  });

  it('extracts trailing :has-text / :text / :text-is safely without corrupting :not() or ancestors', () => {
    assert.deepEqual(selectorToSteps('button:has-text("Save").primary[disabled]'), [
      { kind: 'css', selector: 'button.primary[disabled]' },
      { kind: 'filter', has_text: { match_kind: 'substring', value: 'Save' } },
    ]);

    assert.deepEqual(selectorToSteps('button:has-text(/save/i)'), [
      { kind: 'css', selector: 'button' },
      { kind: 'filter', has_text: { match_kind: 'regex', source: 'save', flags: 'i' } },
    ]);

    // Must not strip :has-text inside :not(...)
    assert.deepEqual(selectorToSteps('div:not(:has-text("foo"))'), [
      { kind: 'css', selector: 'div:not(:has-text("foo"))' },
    ]);

    // Must not hoist ancestor :has-text across combinators even when another pseudo follows
    assert.deepEqual(selectorToSteps('section:has-text("x"):visible > button'), [
      { kind: 'css', selector: 'section:has-text("x"):visible > button' },
    ]);

    // Multiple bare text pseudos emit text + filter (same element)
    assert.deepEqual(selectorToSteps(':has-text("a"):has-text("b")'), [
      { kind: 'text', matcher: { match_kind: 'substring', value: 'a' }, exact: false },
      { kind: 'filter', has_text: { match_kind: 'substring', value: 'b' } },
    ]);

    // :text-is with CSS prefix normalizes internal whitespace
    const textIsSteps = selectorToSteps('div:text-is("Hello   World")');
    assert.equal(textIsSteps.length, 2);
    assert.equal(textIsSteps[1].kind, 'filter');
    if (textIsSteps[1].kind === 'filter' && textIsSteps[1].has_text?.match_kind === 'regex') {
      const re = new RegExp(textIsSteps[1].has_text.source, textIsSteps[1].has_text.flags);
      assert.ok(re.test('  Hello\n  World  '));
      assert.ok(!re.test('Hello World!'));
    } else {
      assert.fail('expected regex matcher for :text-is filter');
    }
  });
});

describe('top-level request, suite test.skip(callback), and expect(locator) sync matchers', () => {
  it('exports top-level request.newContext', () => {
    assert.equal(typeof request.newContext, 'function');
  });

  it('registers suite-level test.skip(callback) and test.fixme(callback) conditions', () => {
    const reg = resetRegistry('virtual-skip-test.spec.ts');
    test.describe('suite', () => {
      test.skip(({ browserName }) => browserName === 'webkit', 'no webkit');
      test.fixme(({ browserName }) => browserName === 'chromium', 'fixme chromium');
      test('runs', async () => {});
    });
    assert.equal(reg.tests.length, 1);
    assert.equal(reg.tests[0].skipConditions?.length, 2);
    assert.equal(reg.tests[0].skipConditions?.[0].reason, 'no webkit');
    assert.equal(reg.tests[0].skipConditions?.[0].fixme, false);
    assert.equal(reg.tests[0].skipConditions?.[1].fixme, true);
  });

  it('retains synchronous value matchers on expect(value)', () => {
    expect({ ok: true }).toBeTruthy();
    expect({ ok: true }).toBeDefined();
  });

  it('supports expect(promise).resolves and expect(promise).rejects', async () => {
    await expect(Promise.resolve(undefined)).resolves.toBeUndefined();
    await expect(Promise.resolve(42)).resolves.toBe(42);
    await expect(Promise.resolve(42)).resolves.not.toBe(99);
    await expect(Promise.reject(new Error('boom'))).rejects.toThrow('boom');
    await expect(Promise.reject(new Error('boom'))).rejects.not.toThrow('other');

    await assert.rejects(
      () => expect(Promise.reject(new Error('nope'))).resolves.toBeUndefined(),
      /promise rejected/
    );
    await assert.rejects(
      () => expect(Promise.resolve('ok')).rejects.toThrow(),
      /promise resolved/
    );
  });

  it('registers test.fail(title, fn) and suite-level test.fail(callback, reason)', () => {
    const reg = resetRegistry('virtual-fail-test.spec.ts');
    test.describe('fail suite', () => {
      test.fail('expected to fail', async () => {});
      test.fail(({ browserName }) => browserName === 'webkit', 'known webkit issue');
      test('conditional fail', async () => {});
    });
    assert.equal(reg.tests.length, 2);
    assert.equal(reg.tests[0].expectedFail, true);
    assert.equal(reg.tests[1].failConditions?.length, 1);
    assert.equal(reg.tests[1].failConditions?.[0].reason, 'known webkit issue');
  });
});
