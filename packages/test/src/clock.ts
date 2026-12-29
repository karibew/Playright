import { assertSupportedOptions } from './optionGuard.ts';

/** What the clock needs from a browser context. */
export interface ClockHost {
  addInitScript(script: string): Promise<void>;
  evaluateInAllFrames(script: string, awaitPromise: boolean): Promise<void>;
  browserName(): string;
}

type InitialClockMode =
  | { kind: 'install'; time: number }
  | { kind: 'pauseAt'; time: number }
  | { kind: 'setFixedTime'; time: number }
  | { kind: 'setSystemTime'; time: number };

/**
 * `page.clock` / `context.clock`, as Playwright drives it: every call is recorded as an init
 * script (so documents loaded later replay it) and run concurrently in the main world of every
 * open page and attached frame (including already-loaded same-origin and cross-origin iframes).
 */
export class ClockImpl {
  private scriptInjected = false;
  private installed = false;
  private queue: Promise<void> = Promise.resolve();
  private readonly host: ClockHost;

  constructor(host: ClockHost) {
    this.host = host;
  }

  private enqueue<T>(fn: () => Promise<T>): Promise<T> {
    const run = this.queue.then(fn, fn);
    this.queue = run.then(
      () => undefined,
      () => undefined
    );
    return run;
  }

  async install(options: { time?: number | string | Date } = {}): Promise<void> {
    assertSupportedOptions('clock.install', options);
    const time = options.time !== undefined ? parseTime(options.time) : Date.now();
    return this.enqueue(async () => {
      const didInitial = await this.installIfNeeded({ kind: 'install', time });
      if (!didInitial) {
        await this.record('install', time);
      }
    });
  }

  async fastForward(ticks: number | string): Promise<void> {
    const ms = parseTicks(ticks);
    return this.enqueue(async () => {
      await this.installIfNeeded();
      await this.record('fastForward', ms);
    });
  }

  async pauseAt(time: number | string | Date): Promise<void> {
    const ms = parseTime(time);
    return this.enqueue(async () => {
      const didInitial = await this.installIfNeeded({ kind: 'pauseAt', time: ms });
      if (!didInitial) {
        await this.record('pauseAt', ms);
      }
    });
  }

  async resume(): Promise<void> {
    return this.enqueue(async () => {
      await this.installIfNeeded();
      await this.record('resume');
    });
  }

  async runFor(ticks: number | string): Promise<void> {
    const ms = parseTicks(ticks);
    return this.enqueue(async () => {
      await this.installIfNeeded();
      await this.record('runFor', ms);
    });
  }

  async setFixedTime(time: number | string | Date): Promise<void> {
    const ms = parseTime(time);
    return this.enqueue(async () => {
      const didInitial = await this.installIfNeeded({ kind: 'setFixedTime', time: ms });
      if (!didInitial) {
        await this.record('setFixedTime', ms);
      }
    });
  }

  async setSystemTime(time: number | string | Date): Promise<void> {
    const ms = parseTime(time);
    return this.enqueue(async () => {
      const didInitial = await this.installIfNeeded({ kind: 'setSystemTime', time: ms });
      if (!didInitial) {
        await this.record('setSystemTime', ms);
      }
    });
  }

  private async record(method: string, param?: number): Promise<void> {
    if (param !== undefined && (typeof param !== 'number' || !Number.isFinite(param))) {
      throw new Error(`Invalid clock argument: ${String(param)}`);
    }
    const arg = param === undefined ? '' : `, ${param}`;
    await this.host.addInitScript(
      `globalThis.__prClock && globalThis.__prClock.controller.log(${JSON.stringify(method)}, ${Date.now()}${arg})`
    );
    const call = method === 'resume' ? 'resume()' : `${method}(${param})`;
    await this.host.evaluateInAllFrames(
      `(async () => { if (!globalThis.__prClock) return; await globalThis.__prClock.controller.${call}; })()`,
      true
    );
  }

  private async installIfNeeded(initial?: InitialClockMode): Promise<boolean> {
    if (this.installed) return false;
    const { CLOCK_SOURCE } = await import('./clockSource.ts');
    // No trailing semicolon: WebKit wraps expressions as `return await (${script});`.
    const script = `(() => {
      const module = {};
      ${CLOCK_SOURCE}
      if (!globalThis.__prClock)
        globalThis.__prClock = module.exports.inject(globalThis, ${JSON.stringify(this.host.browserName())});
    })()`;
    if (!this.scriptInjected) {
      await this.host.addInitScript(script);
      this.scriptInjected = true;
    }
    await this.host.evaluateInAllFrames(script, false);
    if (!initial) {
      // Initialize ClockController's wall-clock time to real Date.now() so calling
      // fastForward/runFor/resume without prior install() never jumps to 1970.
      await this.record('install', Date.now());
    } else if (initial.kind === 'pauseAt') {
      // Atomically install at `initial.time` and pause with zero real-time tick gap so
      // `page.clock.pauseAt(<pastDate>)` without prior `install()` never throws
      // "Cannot fast-forward to the past".
      const logNow = Date.now();
      await this.host.addInitScript(
        `globalThis.__prClock && (globalThis.__prClock.controller.log("install", ${logNow}, ${initial.time}), globalThis.__prClock.controller.log("pauseAt", ${logNow}, ${initial.time}))`
      );
      await this.host.evaluateInAllFrames(
        `(async () => { if (!globalThis.__prClock) return; globalThis.__prClock.controller.install(${initial.time}); await globalThis.__prClock.controller.pauseAt(${initial.time}); })()`,
        true
      );
    } else {
      await this.record(initial.kind, initial.time);
    }
    this.installed = true;
    return true;
  }
}

/** `'01:10:00'`, `'10:00'` or a number of milliseconds, as Playwright parses ticks. */
function parseTicks(value: number | string): number {
  if (typeof value === 'number') {
    if (!Number.isFinite(value)) throw new Error(`Invalid ticks: ${value}`);
    return value;
  }
  if (typeof value !== 'string') {
    throw new Error(`Clock only understands numbers, 'mm:ss' and 'hh:mm:ss'`);
  }
  if (!value) return 0;
  const parts = value.split(':');
  if (parts.length > 3 || !/^(\d\d:){0,2}\d\d?$/.test(value)) {
    throw new Error(`Clock only understands numbers, 'mm:ss' and 'hh:mm:ss'`);
  }
  let ms = 0;
  for (let i = parts.length - 1; i >= 0; i--) {
    const n = parseInt(parts[i], 10);
    if (n >= 60) throw new Error(`Invalid time ${value}`);
    ms += n * Math.pow(60, parts.length - i - 1);
  }
  return ms * 1000;
}

function parseTime(time: number | string | Date): number {
  if (typeof time === 'number') {
    if (!Number.isFinite(time)) throw new Error(`Invalid date: ${time}`);
    return time;
  }
  if (typeof time === 'string') {
    const ms = Date.parse(time);
    if (!Number.isFinite(ms)) throw new Error(`Invalid date: ${time}`);
    return ms;
  }
  if (time instanceof Date || Object.prototype.toString.call(time) === '[object Date]') {
    const ms = Date.prototype.getTime.call(time);
    if (typeof ms !== 'number' || !Number.isFinite(ms)) {
      throw new Error(`Invalid date: ${time}`);
    }
    return ms;
  }
  throw new Error(`Invalid date: ${String(time)}`);
}
