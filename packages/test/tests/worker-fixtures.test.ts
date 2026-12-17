import assert from 'node:assert/strict';
import { afterEach, test } from 'node:test';
import { WorkerFixtures } from '../src/workerFixtures.ts';
import { resetRegistry, test as base, type RegisteredFixture, type RegisteredTest } from '../src/runner.ts';
import type { WorkerInfo } from '../src/types.ts';

const previousIndex = process.env.TEST_WORKER_INDEX;
afterEach(() => {
  if (previousIndex === undefined) delete process.env.TEST_WORKER_INDEX;
  else process.env.TEST_WORKER_INDEX = previousIndex;
});

const info: WorkerInfo = { project: { name: '', use: {} }, workerIndex: 0, parallelIndex: 0, config: {} };
function worker(fn: RegisteredFixture['fn']): RegisteredFixture {
  return { scope: 'worker', isOption: false, auto: false, deps: [], fn };
}
function spec(customFixtures: Record<string, RegisteredFixture>) {
  return { customFixtures, useOptions: {} } as RegisteredTest;
}

test('worker fixtures share registrations across files and unwind in reverse setup order', async () => {
  const events: string[] = [];
  const make = (name: string) => worker(async (_, use, workerInfo) => {
    assert.equal('title' in workerInfo, false);
    events.push('+' + name);
    await use(name);
    events.push('-' + name);
  });
  const a = make('a');
  const b = make('b');
  const pool = new WorkerFixtures(0, 2);
  for (const def of [a, { ...a, origin: a }]) {
    assert.equal(pool.forTest(spec({ a: def, b })), 0);
    const values = {};
    await pool.resolve('a', def, values, info);
    await pool.resolve('b', b, values, info);
    assert.deepEqual(values, { a: 'a', b: 'b' });
  }
  assert.deepEqual(events, ['+a', '+b']);
  await pool.close();
  assert.deepEqual(events, ['+a', '+b', '-b', '-a']);
});

test('only worker-scoped registration changes switch logical workers', async () => {
  const pool = new WorkerFixtures(1, 3);
  const a = worker(async (_, use) => use(1));
  assert.equal(pool.forTest(spec({})), 1);
  assert.equal(pool.forTest(spec({ a })), 4);
  assert.equal(process.env.TEST_WORKER_INDEX, '4');
  assert.equal(pool.forTest(spec({ b: { ...a, scope: 'test' } })), 1);
  assert.equal(pool.forTest(spec({ a })), 4);
  await pool.close();
});

test('promise-valued fixtures remain pending until worker teardown and teardown errors propagate', async () => {
  const pool = new WorkerFixtures(0, 1);
  const a = worker(async (_, use) => {
    let release!: () => void;
    await use(new Promise<void>(resolve => { release = resolve; }));
    release();
    throw new Error('cleanup failed');
  });
  pool.forTest(spec({ a }));
  const values: Record<string, unknown> = {};
  await pool.resolve('a', a, values, info);
  assert.ok(values.a instanceof Promise);
  await assert.rejects(pool.close(), /cleanup failed/);
  await values.a;
});

test('missing use is a setup failure and cannot stall teardown', async () => {
  const pool = new WorkerFixtures(0, 1);
  const a = worker(async () => {});
  pool.forTest(spec({ a }));
  await assert.rejects(pool.resolve('a', a, {}, info), /use\(\) was not called in fixture "a"/);
  await pool.close();
});

test('shutdown has a deadline when a worker fixture hangs after use()', async () => {
  const pool = new WorkerFixtures(0, 1);
  const a = worker(async (_, use) => {
    await use('value');
    await new Promise<void>(() => {});
  });
  pool.forTest(spec({ a }));
  assert.equal(pool.compatible(spec({})), false);
  assert.equal(pool.compatible(spec({ a })), true);
  await pool.resolve('a', a, {}, info);
  await assert.rejects(pool.close(10), /Worker fixture teardown timeout/);
});

test('a rejected worker fixture is evicted before retrying setup', async () => {
  let attempts = 0;
  const a = worker(async (_, use) => {
    if (++attempts === 1) throw new Error('first setup failed');
    await use('ok');
  });
  const pool = new WorkerFixtures(0, 1);
  pool.forTest(spec({ a }));
  await assert.rejects(pool.resolve('a', a, {}, info), /first setup failed/);
  assert.equal(pool.hasInstances(), false);
  const values = {};
  await pool.resolve('a', a, values, info);
  assert.deepEqual(values, { a: 'ok' });
  assert.equal(attempts, 2);
  assert.equal(pool.hasInstances(), true);
  await pool.close();
  assert.equal(pool.hasInstances(), false);
});

test('test.use worker options partition derived fixtures across suites', async () => {
  const reg = resetRegistry('languages.spec.ts');
  const setups: string[] = [];
  const localized = base.extend<{ language: string; greeting: string }>({
    language: ['default', { option: true, scope: 'worker' }],
    greeting: [async ({ language }, use) => {
      setups.push(language);
      await use('hello-' + language);
    }, { scope: 'worker' }],
  });
  for (const language of ['en', 'fr', 'en']) {
    localized.describe('suite ' + reg.tests.length, () => {
      localized.use({ language });
      localized('example', () => {});
    });
  }
  const pool = new WorkerFixtures(0, 1);
  const greetings = [];
  for (const t of reg.tests) {
    pool.forTest(t);
    const values: Record<string, unknown> = { ...t.useOptions };
    await pool.resolve('greeting', t.customFixtures.greeting, values, info);
    greetings.push(values.greeting);
  }
  assert.deepEqual(greetings, ['hello-en', 'hello-fr', 'hello-en']);
  assert.deepEqual(setups, ['en', 'fr']);
  await pool.close();
});

test('object worker options use identity without invoking serialization', async () => {
  const pool = new WorkerFixtures(0, 1);
  const option = { ...worker(undefined), isOption: true };
  const withValue = (value: unknown) => {
    const t = spec({ option });
    Object.assign(t.useOptions, { option: value });
    return pool.forTest(t);
  };
  const cyclic = {};
  Object.assign(cyclic, { cyclic });
  assert.equal(withValue(cyclic), 0);
  assert.equal(withValue({}), 1);
  assert.equal(withValue(cyclic), 0);
  assert.equal(withValue(1n), 2);
  assert.equal(withValue(1n), 2);
  await pool.close();
});
