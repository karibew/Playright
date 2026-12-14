import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { describe, it } from 'node:test';
import { pathToFileURL } from 'node:url';
import { expect } from '../src/index.ts';
import {
  setActiveExpectContext,
  type ActiveExpectContext,
} from '../src/expect.ts';

function makeExpectContext(
  tmpDir: string,
  overrides: Partial<ActiveExpectContext> = {}
): ActiveExpectContext {
  const specFile = path.join(tmpDir, 'sample.spec.ts');
  const snapshotDir = overrides.snapshotDir ?? '__screenshots__';
  return {
    testInfo: {
      title: 'snapshot test',
      titlePath: ['suite', 'snapshot test'],
      file: specFile,
      line: 1,
      retry: 0,
      projectName: 'chromium',
      project: { name: 'chromium', use: {} },
      workerIndex: 0,
      parallelIndex: 0,
      repeatEachIndex: 0,
      outputDir: path.join(tmpDir, 'test-results'),
      snapshotPath: (...segments: string[]) =>
        path.join(tmpDir, snapshotDir, path.basename(specFile), ...segments),
      timeout: 30_000,
      expectedStatus: 'passed',
      attachments: [],
      annotations: [],
      tags: [],
      attach: async () => {},
      outputPath: (...p: string[]) => path.join(tmpDir, 'test-results', ...p),
    },
    engine: 'chromium',
    updateSnapshots: false,
    defaultExpectTimeout: 5000,
    snapshotDir,
    softErrors: [],
    ...overrides,
  };
}

describe('expect().toBeNaN()', () => {
  it('matches NaN values and rejects non-NaN numbers and non-numbers', () => {
    expect(NaN).toBeNaN();
    expect(Number.NaN).toBeNaN();
    expect(0 / 0).toBeNaN();
    expect(NaN).not.not.toBeNaN();

    for (const val of [0, -0, 1, -1, Infinity, -Infinity, 'NaN', '', undefined, null, {}, [], new Number(NaN)]) {
      expect(val).not.toBeNaN();
      assert.throws(() => expect(val).toBeNaN(), /toBeNaN/);
    }

    assert.throws(() => expect(NaN).not.toBeNaN(), /not\.toBeNaN/);
  });

  it('works with expect.soft, custom messages, and expect.poll', async () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-nan-'));
    const ctx = makeExpectContext(tmp);
    setActiveExpectContext(ctx);
    try {
      expect.soft(42, 'should be NaN').toBeNaN();
      assert.equal(ctx.softErrors?.length, 1);
      assert.match(ctx.softErrors![0].message, /should be NaN/);
      assert.match(ctx.softErrors![0].message, /Expected: NaN/);

      let count = 0;
      await expect
        .poll(() => (++count >= 2 ? NaN : count), { intervals: [5] })
        .toBeNaN();
      assert.equal(count, 2);

      let n = NaN;
      await expect
        .poll(() => {
          const cur = n;
          n = 1;
          return cur;
        }, { intervals: [5] })
        .not.toBeNaN();
    } finally {
      setActiveExpectContext(null);
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });
});

describe('expect().toBeInstanceOf()', () => {
  class Base {}
  class Derived extends Base {}
  class CustomCheck {
    static [Symbol.hasInstance](val: unknown) {
      return typeof val === 'object' && val !== null && (val as { tag?: string }).tag === 'custom';
    }
  }

  it('checks prototype inheritance, built-ins, and Symbol.hasInstance', () => {
    expect(new Derived()).toBeInstanceOf(Derived);
    expect(new Derived()).toBeInstanceOf(Base);
    expect(new Derived()).toBeInstanceOf(Object);
    expect(new Base()).not.toBeInstanceOf(Derived);

    expect(new Error('boom')).toBeInstanceOf(Error);
    expect(new TypeError('bad')).toBeInstanceOf(Error);
    expect(new TypeError('bad')).toBeInstanceOf(TypeError);
    expect(new Date()).toBeInstanceOf(Date);
    expect(/abc/).toBeInstanceOf(RegExp);
    expect([1, 2]).toBeInstanceOf(Array);
    expect(new Map()).toBeInstanceOf(Map);
    expect(new Set()).toBeInstanceOf(Set);
    expect(() => {}).toBeInstanceOf(Function);
    expect({ tag: 'custom' }).toBeInstanceOf(CustomCheck);
    expect({ tag: 'other' }).not.toBeInstanceOf(CustomCheck);

    // Primitives and null-prototype objects
    expect('hello').not.toBeInstanceOf(String);
    expect(42).not.toBeInstanceOf(Number);
    expect(null).not.toBeInstanceOf(Object);
    expect(undefined).not.toBeInstanceOf(Object);
    expect(Object.create(null)).not.toBeInstanceOf(Object);

    assert.throws(
      () => expect(new Base()).toBeInstanceOf(Derived),
      /Expected constructor: Derived[\s\S]*Received constructor: Base/
    );
    assert.throws(
      () => expect(null).toBeInstanceOf(Object),
      /Expected constructor: Object[\s\S]*Received value: null/
    );
    assert.throws(
      () => expect(new Derived()).not.toBeInstanceOf(Base),
      /Expected constructor: not Base/
    );
  });

  it('throws a matcher error when expected is not a function (even under .not)', () => {
    assert.throws(
      () => expect({}).toBeInstanceOf('Object'),
      /Matcher error: expected value must be a prototype function/
    );
    assert.throws(
      () => expect({}).not.toBeInstanceOf(null),
      /Matcher error: expected value must be a prototype function/
    );
    assert.throws(
      () => expect({}).not.toBeInstanceOf(123),
      /Matcher error: expected value must be a prototype function/
    );
    // Arrow function has no prototype
    assert.throws(() => expect({}).toBeInstanceOf(() => {}), TypeError);
  });

  it('works with expect.soft and expect.poll', async () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-inst-'));
    const ctx = makeExpectContext(tmp);
    setActiveExpectContext(ctx);
    try {
      expect.soft('not-a-date').toBeInstanceOf(Date);
      assert.equal(ctx.softErrors?.length, 1);

      let tries = 0;
      await expect
        .poll(() => (++tries >= 2 ? new Date() : 'pending'), { intervals: [5] })
        .toBeInstanceOf(Date);
      assert.equal(tries, 2);
    } finally {
      setActiveExpectContext(null);
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });
});

describe('expect().toHaveProperty()', () => {
  it('supports dot paths, bracket indices, quoted keys, and array paths', () => {
    const obj = {
      a: {
        b: { c: 42 },
        list: [{ name: 'first' }, { name: 'second' }],
        'dotted.key': { 'quoted"key': 'ok' },
        'single.key': 'yes',
      },
      'top.dot': 99,
      '': 'empty-key',
    };

    expect(obj).toHaveProperty('a');
    expect(obj).toHaveProperty('a.b.c');
    expect(obj).toHaveProperty('a.b.c', 42);
    expect(obj).toHaveProperty('a.list[0].name', 'first');
    expect(obj).toHaveProperty('a.list.1.name', 'second');
    expect(obj).toHaveProperty(['a', 'list', 1, 'name'], 'second');
    expect(obj).toHaveProperty('a["dotted.key"]["quoted\\"key"]', 'ok');
    expect(obj).toHaveProperty("a['single.key']", 'yes');
    expect(obj).toHaveProperty(['top.dot'], 99);
    expect(obj).toHaveProperty([''], 'empty-key');
    expect(obj).not.toHaveProperty('top.dot');
    expect(obj).not.toHaveProperty('a.b.missing');
    expect(obj).not.toHaveProperty('a.b.c', 43);
    expect(obj).not.toHaveProperty('');

    // Top-level array
    expect([{ x: 1 }, { x: 2 }]).toHaveProperty('[1].x', 2);
  });

  it('distinguishes missing property from property set to undefined', () => {
    const obj: { present?: number; other: number } = { present: undefined, other: 1 };

    expect(obj).toHaveProperty('present');
    expect(obj).toHaveProperty('present', undefined);
    expect(obj).not.toHaveProperty('missing');
    expect(obj).not.toHaveProperty('missing', undefined);
    expect(obj).not.toHaveProperty('other', undefined);

    assert.throws(() => expect(obj).toHaveProperty('missing'), /Expected path: "missing"/);
    assert.throws(
      () => expect(obj).toHaveProperty('missing', undefined),
      /Expected path: "missing"[\s\S]*Expected value: undefined/
    );
    assert.throws(
      () => expect(obj).toHaveProperty('other', undefined),
      /Expected value: undefined[\s\S]*Received value: 1/
    );
    assert.throws(
      () => expect(obj).not.toHaveProperty('present', undefined),
      /Expected path: not "present"/
    );
  });

  it('supports deep equality, asymmetric matchers, prototypes, primitives, and null/undefined received', () => {
    expect({ user: { id: 7, tags: ['a', 'b'] } }).toHaveProperty('user', {
      id: expect.any(Number),
      tags: expect.arrayContaining(['b']),
    });

    class Box {
      get size() {
        return 10;
      }
    }
    expect(new Box()).toHaveProperty('size', 10);

    const nullProto = Object.create(null);
    nullProto.k = 'v';
    expect(nullProto).toHaveProperty('k', 'v');
    expect(nullProto).not.toHaveProperty('missing');

    expect('hello').toHaveProperty('length', 5);

    const sparse: unknown[] = [1, , 3];
    expect(sparse).toHaveProperty('0', 1);
    expect(sparse).not.toHaveProperty('1');

    expect(null).not.toHaveProperty('a');
    expect(undefined).not.toHaveProperty('a');
    assert.throws(() => expect(null).toHaveProperty('a'), /Received value: null/);
  });

  it('throws a matcher error on invalid keyPath (even under .not)', () => {
    assert.throws(
      () => expect({ a: 1 }).toHaveProperty(123 as unknown as string),
      /Matcher error: expected path must be a string or array/
    );
    assert.throws(
      () => expect({ a: 1 }).not.toHaveProperty(null as unknown as string),
      /Matcher error: expected path must be a string or array/
    );
  });

  it('works with expect.soft and expect.poll (preserving explicit undefined value)', async () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-prop-'));
    const ctx = makeExpectContext(tmp);
    setActiveExpectContext(ctx);
    try {
      expect.soft({ a: 1 }).toHaveProperty('a', 2);
      assert.equal(ctx.softErrors?.length, 1);

      let step = 0;
      await expect
        .poll(() => (++step >= 2 ? { nested: { ready: true } } : { nested: { ready: false } }), {
          intervals: [5],
        })
        .toHaveProperty('nested.ready', true);

      // Polling with explicit undefined must still fail when property is missing
      let pStep = 0;
      await expect
        .poll(() => (++pStep >= 2 ? { a: undefined } : {}), { intervals: [5] })
        .toHaveProperty('a', undefined);
      assert.equal(pStep, 2);
    } finally {
      setActiveExpectContext(null);
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });
});

describe('expect().toThrowError()', () => {
  it('matches thrown errors by presence, string, RegExp, constructor, and Error instance', () => {
    const throwType = () => {
      throw new TypeError('invalid token 42');
    };
    const noThrow = () => 'ok';

    expect(throwType).toThrowError();
    expect(throwType).toThrowError('invalid token');
    expect(throwType).toThrowError(/token \d+/g);
    expect(throwType).toThrowError(TypeError);
    expect(throwType).toThrowError(Error);
    expect(throwType).toThrowError(new TypeError('invalid token'));

    expect(noThrow).not.toThrowError();
    expect(throwType).not.toThrowError('other message');
    expect(throwType).not.toThrowError(/other/);
    expect(throwType).not.toThrowError(RangeError);

    assert.throws(() => expect(noThrow).toThrowError(), /Expected function to throw/);
    assert.throws(() => expect(throwType).toThrowError('nope'), /to match nope/);
    assert.throws(() => expect(throwType).not.toThrowError('invalid'), /Expected function not to throw/);
    assert.throws(
      () => expect(123).toThrowError(),
      /expect\(fn\)\.toThrowError\(\) requires a function/
    );
  });

  it('works with expect.soft and custom messages', () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-throw-'));
    const ctx = makeExpectContext(tmp);
    setActiveExpectContext(ctx);
    try {
      expect.soft(() => {}, 'must fail').toThrowError();
      assert.equal(ctx.softErrors?.length, 1);
      assert.match(ctx.softErrors![0].message, /must fail/);
    } finally {
      setActiveExpectContext(null);
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });
});

describe('expect().toMatchSnapshot()', () => {
  it('creates missing text snapshot, matches on subsequent run, fails on diff, and updates with updateSnapshots', () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-snap-txt-'));
    try {
      const ctx = makeExpectContext(tmp, { updateSnapshots: false });
      setActiveExpectContext(ctx);

      // 1. First run: creates file and throws Playwright-compatible missing snapshot error
      assert.throws(
        () => expect('hello world\n').toMatchSnapshot('greeting.txt'),
        /A snapshot doesn't exist at .*greeting\.txt, writing actual\./
      );
      const snapFile = ctx.testInfo.snapshotPath('greeting.txt');
      assert.equal(fs.readFileSync(snapFile, 'utf8'), 'hello world\n');

      // 2. Second run: exact match passes synchronously (returns undefined)
      const ret = expect('hello world\n').toMatchSnapshot('greeting.txt');
      assert.equal(ret, undefined);

      // 3. Mismatch fails with expected & received
      assert.throws(
        () => expect('goodbye world\n').toMatchSnapshot('greeting.txt'),
        /Snapshot comparison failed[\s\S]*Expected: "hello world\\n"[\s\S]*Received: "goodbye world\\n"/
      );
      assert.equal(ctx.lastExpected, '"hello world\\n"');
      assert.equal(ctx.lastActual, '"goodbye world\\n"');

      // 4. updateSnapshots: true overwrites baseline and passes
      ctx.updateSnapshots = true;
      expect('goodbye world\n').toMatchSnapshot('greeting.txt');
      assert.equal(fs.readFileSync(snapFile, 'utf8'), 'goodbye world\n');

      // 5. updateSnapshots: true on a brand new snapshot passes without throwing
      expect('brand new').toMatchSnapshot(['nested', 'dir', 'new.txt']);
      assert.equal(
        fs.readFileSync(ctx.testInfo.snapshotPath('nested', 'dir', 'new.txt'), 'utf8'),
        'brand new'
      );
    } finally {
      setActiveExpectContext(null);
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });

  it('supports Buffer and Uint8Array binary snapshots and options object { name }', () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-snap-bin-'));
    try {
      const ctx = makeExpectContext(tmp, { updateSnapshots: true });
      setActiveExpectContext(ctx);

      const bytes = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x00, 0x01]);
      expect(bytes).toMatchSnapshot({ name: 'img.bin' });

      ctx.updateSnapshots = false;
      expect(new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x00, 0x01])).toMatchSnapshot('img.bin');

      assert.throws(
        () => expect(Buffer.from([0x00, 0x01])).toMatchSnapshot('img.bin'),
        /Snapshot comparison failed[\s\S]*Expected: 6 bytes[\s\S]*Received: 2 bytes/
      );
    } finally {
      setActiveExpectContext(null);
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });

  it('auto-generates sequential snapshot names when name is omitted', () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-snap-auto-'));
    try {
      const ctx = makeExpectContext(tmp, { updateSnapshots: true });
      setActiveExpectContext(ctx);

      expect('first').toMatchSnapshot();
      expect(Buffer.from([1, 2, 3])).toMatchSnapshot();

      const firstPath = ctx.testInfo.snapshotPath('suite-snapshot-test-1.txt');
      const secondPath = ctx.testInfo.snapshotPath('suite-snapshot-test-2.dat');
      assert.equal(fs.readFileSync(firstPath, 'utf8'), 'first');
      assert.deepEqual(fs.readFileSync(secondPath), Buffer.from([1, 2, 3]));
    } finally {
      setActiveExpectContext(null);
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });

  it('rejects .not and non-string/non-Buffer values, and works with expect.soft', () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'pr-snap-err-'));
    try {
      const ctx = makeExpectContext(tmp);
      setActiveExpectContext(ctx);

      assert.throws(
        () => expect('abc').not.toMatchSnapshot('a.txt'),
        /cannot be used with \.not/
      );
      assert.throws(
        () => expect({ a: 1 }).toMatchSnapshot('a.txt'),
        /Matcher error: received value must be a string or Buffer/
      );

      expect.soft('first-run').toMatchSnapshot('soft.txt');
      assert.equal(ctx.softErrors?.length, 1);
      assert.match(ctx.softErrors![0].message, /A snapshot doesn't exist at /);
    } finally {
      setActiveExpectContext(null);
      fs.rmSync(tmp, { recursive: true, force: true });
    }
  });
});

describe('expect.extend and built dist artifacts', () => {
  it('preserves all 5 generic matchers on extended expect and in dist/index.js + dist/index.d.ts', async () => {
    const extended = expect.extend({
      toBePositive(received: number) {
        return { pass: received > 0, message: () => 'expected positive' };
      },
    });
    extended(NaN).toBeNaN();
    extended(new Date()).toBeInstanceOf(Date);
    extended({ a: 1 }).toHaveProperty('a', 1);
    extended(() => {
      throw new Error('x');
    }).toThrowError('x');
    extended(1).toBePositive();

    const distJsUrl = pathToFileURL(
      path.resolve(import.meta.dirname, '../dist/index.js')
    ).href;
    const dist = await import(distJsUrl);
    dist.expect(NaN).toBeNaN();
    dist.expect(new Error('e')).toBeInstanceOf(Error);
    dist.expect({ k: [10, 20] }).toHaveProperty('k[1]', 20);
    dist.expect(() => {
      throw new RangeError('boom');
    }).toThrowError(RangeError);

    const dts = fs.readFileSync(
      path.resolve(import.meta.dirname, '../dist/index.d.ts'),
      'utf8'
    );
    for (const name of ['toBeNaN', 'toBeInstanceOf', 'toHaveProperty', 'toThrowError', 'toMatchSnapshot']) {
      assert.ok(dts.includes(`${name}(`), `dist/index.d.ts missing ${name}`);
    }
  });
});
