import { assertSupportedOptions } from './optionGuard.ts';

/** What the clock needs from a browser context. */
export interface ClockHost {
  addInitScript(script: string): Promise<void>;
  evaluateInAllFrames(script: string, awaitPromise: boolean): Promise<void>;
  browserName(): string;
}

/**
 * `page.clock` / `context.clock`, as Playwright drives it: every call is recorded as an init
 * script (so documents loaded later replay it) and run concurrently in the main world of every
 * open page and attached frame (including already-loaded same-origin and cross-origin iframes).
 */
export class ClockImpl {
  private installed = false;
  private installPromise: Promise<void> | null = null;
  private readonly host: ClockHost;

  constructor(host: ClockHost) {
    this.host = host;
  }

  async install(options: { time?: number | string | Date } = {}): Promise<void> {
    assertSupportedOptions('clock.install', options);
    await this.installIfNeeded();
    const time = options.time !== undefined ? parseTime(options.time) : Date.now();
    await this.record('install', time);
  }

  async fastForward(ticks: number | string): Promise<void> {
    await this.installIfNeeded();
    await this.record('fastForward', parseTicks(ticks));
  }

  async pauseAt(time: number | string | Date): Promise<void> {
    await this.installIfNeeded();
    await this.record('pauseAt', parseTime(time));
  }

  async resume(): Promise<void> {
    await this.installIfNeeded();
    await this.record('resume');
  }

  async runFor(ticks: number | string): Promise<void> {
    await this.installIfNeeded();
    await this.record('runFor', parseTicks(ticks));
  }

  async setFixedTime(time: number | string | Date): Promise<void> {
    await this.installIfNeeded();
    await this.record('setFixedTime', parseTime(time));
  }

  async setSystemTime(time: number | string | Date): Promise<void> {
    await this.installIfNeeded();
    await this.record('setSystemTime', parseTime(time));
  }

  private async record(method: string, param?: number): Promise<void> {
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

  private async installIfNeeded(): Promise<void> {
    if (this.installed) return;
    if (!this.installPromise) {
      this.installPromise = (async () => {
        const { CLOCK_SOURCE } = await import('./clockSource.ts');
        // No trailing semicolon: WebKit wraps expressions as `return await (${script});`.
        const script = `(() => {
      const module = {};
      ${CLOCK_SOURCE}
      if (!globalThis.__prClock)
        globalThis.__prClock = module.exports.inject(globalThis, ${JSON.stringify(this.host.browserName())});
    })()`;
        await this.host.addInitScript(script);
        await this.host.evaluateInAllFrames(script, false);
        this.installed = true;
      })().catch((err) => {
        this.installPromise = null;
        throw err;
      });
    }
    await this.installPromise;
  }
}

/** `'01:10:00'`, `'10:00'` or a number of milliseconds, as Playwright parses ticks. */
function parseTicks(value: number | string): number {
  if (typeof value === 'number') {
    if (!Number.isFinite(value)) throw new Error(`Invalid ticks: ${value}`);
    return value;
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
  if (!time) return 0;
  if (typeof time === 'number') return time;
  const date = typeof time === 'string' ? new Date(time) : time;
  if (!Number.isFinite(date.getTime())) throw new Error(`Invalid date: ${time}`);
  return date.getTime();
}
