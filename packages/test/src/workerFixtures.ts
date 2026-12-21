import type { RegisteredFixture, RegisteredTest } from './runner.ts';
import type { TestInfo, WorkerInfo } from './types.ts';

type Instance = {
  ready: Promise<{ value: unknown }>;
  dispose(): Promise<void>;
};

function start(name: string, def: RegisteredFixture, fixtures: Record<string, unknown>, info: WorkerInfo): Instance {
  let resume!: () => void;
  const teardown = new Promise<void>(resolve => { resume = resolve; });
  let provide!: (result: { value: unknown }) => void;
  let fail!: (error: unknown) => void;
  const ready = new Promise<{ value: unknown }>((resolve, reject) => {
    provide = resolve;
    fail = reject;
  });
  let used = false;
  // Start one fixture and suspend it inside use() until the worker shuts down.
  // Box the value: a supplied Promise belongs to the test, not fixture setup.
  const running = (async () => {
    await def.fn!(fixtures, async value => {
      if (used) throw new Error(`use() was called twice in fixture "${name}"`);
      used = true;
      provide({ value });
      await teardown;
    }, info as TestInfo);
    if (!used) throw new Error(`use() was not called in fixture "${name}"`);
  })();
  running.catch(fail);
  return {
    ready,
    async dispose() {
      resume();
      // A setup failure already reached the test via ready. Don't block worker
      // shutdown on an interrupted setup which never got to use().
      if (used) await running;
    },
  };
}

type Pool = {
  index: number;
  instances: Map<RegisteredFixture, Instance>;
};

/** Worker fixture lifetime is shared across files with the same registrations.
 * Test-only overrides never change worker identity. */
export class WorkerFixtures {
  private readonly ids = new Map<unknown, number>();
  private readonly pools = new Map<string, Pool>();
  private active!: Pool;
  closing = false;

  private readonly firstIndex: number;
  private readonly stride: number;

  private readonly resources?: (info: WorkerInfo) => Record<string, unknown>;

  constructor(firstIndex: number, stride: number, resources?: (info: WorkerInfo) => Record<string, unknown>) {
    this.resources = resources;
    this.firstIndex = firstIndex;
    this.stride = stride;
  }

  // Map keys compare primitives by value and objects by identity. Never
  // serialize user option values (which may be cyclic, BigInt or functions).
  private id(value: unknown): number {
    if (!this.ids.has(value)) this.ids.set(value, this.ids.size);
    return this.ids.get(value)!;
  }

  private signature(test: RegisteredTest): string {
    const options = test.useOptions as Record<string, unknown>;
    const signature = Object.entries(test.customFixtures)
      .filter(([, def]) => def.scope === 'worker')
      .map(([name, def]) => {
        const layers: number[] = [];
        let optionId: number | undefined;
        for (let layer: RegisteredFixture | undefined = def; layer; layer = layer.parent) {
          layers.push(this.id(layer.origin ?? layer));
          if (layer.isOption && Object.hasOwn(options, name)) {
            optionId = this.id(options[name]);
          }
        }
        return [name, layers, optionId] as const;
      })
      .sort(([a], [b]) => a.localeCompare(b));
    return JSON.stringify(signature);
  }

  compatible(test: RegisteredTest): boolean {
    return this.active !== undefined && this.pools.get(this.signature(test)) === this.active;
  }

  forTest(test: RegisteredTest): number {
    const key = this.signature(test);
    let pool = this.pools.get(key);
    if (!pool) {
      pool = { index: this.firstIndex + this.pools.size * this.stride, instances: new Map() };
      this.pools.set(key, pool);
    }
    this.active = pool;
    process.env.TEST_WORKER_INDEX = String(pool.index);
    return pool.index;
  }

  async resolve(
    name: string,
    def: RegisteredFixture,
    fixtures: Record<string, unknown>,
    info: WorkerInfo,
    builtins?: Record<string, unknown>
  ) {
    const key = def.origin ?? def;
    const instances = this.active.instances;
    let instance = instances.get(key);
    if (!instance) {
      // A test or suite owns its own contexts. A worker fixture must receive
      // factories that outlive both, without replacing an explicit override.
      const inputs = { ...fixtures };
      if (builtins && this.resources) {
        for (const [key, value] of Object.entries(this.resources(info))) {
          if (inputs[key] === builtins[key]) inputs[key] = value;
        }
      }
      instance = start(name, def, inputs, { ...info });
      instances.set(key, instance);
    }
    let result;
    try {
      result = await instance.ready;
    } catch (error) {
      // A failed setup must not poison the next attempt in this pool.
      if (instances.get(key) === instance) instances.delete(key);
      throw error;
    }
    fixtures[name] = result.value;
  }

  hasInstances(): boolean {
    for (const pool of this.pools.values()) {
      if (pool.instances.size) return true;
    }
    return false;
  }

  async close(timeoutMs = 30_000) {
    this.closing = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const timeout = new Promise<never>((_, reject) => {
      if (timeoutMs > 0) timer = setTimeout(() => reject(new Error(
        `Worker fixture teardown timeout of ${timeoutMs}ms exceeded.`
      )), timeoutMs);
    });
    try {
      await Promise.race([this.disposePools(), timeout]);
    } finally {
      if (timer) clearTimeout(timer);
    }
  }

  private async disposePools() {
    const errors: string[] = [];
    for (const pool of [...this.pools.values()].reverse()) {
      process.env.TEST_WORKER_INDEX = String(pool.index);
      for (const instance of [...pool.instances.values()].reverse()) {
        try {
          await instance.dispose();
        } catch (error) {
          errors.push(String(error));
        }
      }
    }
    this.pools.clear();
    if (errors.length) throw new Error(errors.join('\n'));
  }
}
