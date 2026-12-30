import { DaemonSocketClient } from './ipc.ts';
import type {
  CheckOptions,
  ClickOptions,
  FilePayload,
  FillOptions,
  ForceTimeoutOptions,
  HoverOptions,
  Locator,
  PressOptions,
  SelectOptionInput,
  SelectOptionOptions,
  SetInputFilesOptions,
  TapOptions,
  TimeoutOption,
} from './types.ts';

/** Brand symbol identifying `PageImpl` instances without requiring a value import of `page.ts`. */
export const PAGE_BRAND: unique symbol = Symbol.for('playright.PageImpl');

export function isPageBrand(val: unknown): boolean {
  return (
    typeof val === 'object' &&
    val !== null &&
    (val as Record<symbol, unknown>)[PAGE_BRAND] === true
  );
}

/**
 * Normalizes method-shorthand functions (`foo(x) { ... }`) to valid function expressions
 * (`function foo(x) { ... }`) so `(${src})(...)` parses cleanly.
 */
export function normalizeFnSource(raw: string): string {
  const trimmed = raw.trim();
  if (
    /^(?:async\s+)?[A-Za-z_$][\w$]*\s*=>/.test(trimmed) ||
    /^(?:async\s*)?\([^)]*\)\s*=>/.test(trimmed) ||
    /^(?:async\s+)?function\b/.test(trimmed) ||
    /^\(/.test(trimmed)
  ) {
    return trimmed;
  }
  if (/^async\b/.test(trimmed)) {
    const rest = trimmed.slice('async'.length).trimStart();
    if (/^[A-Za-z_$][\w$]*\s*\(/.test(rest) || rest.startsWith('(')) {
      return `async function ${rest}`;
    }
  } else if (/^[A-Za-z_$][\w$]*\s*\(/.test(trimmed)) {
    return `function ${trimmed}`;
  }
  return trimmed;
}

/** MIME type map by file extension for in-memory files given without an explicit MIME type. */
export const MIME_BY_EXT: Record<string, string> = {
  txt: 'text/plain',
  html: 'text/html',
  htm: 'text/html',
  css: 'text/css',
  csv: 'text/csv',
  js: 'text/javascript',
  mjs: 'text/javascript',
  json: 'application/json',
  xml: 'application/xml',
  pdf: 'application/pdf',
  zip: 'application/zip',
  gz: 'application/gzip',
  md: 'text/markdown',
  png: 'image/png',
  jpg: 'image/jpeg',
  jpeg: 'image/jpeg',
  gif: 'image/gif',
  webp: 'image/webp',
  svg: 'image/svg+xml',
  ico: 'image/vnd.microsoft.icon',
  bmp: 'image/bmp',
  avif: 'image/avif',
  mp3: 'audio/mpeg',
  wav: 'audio/wav',
  ogg: 'audio/ogg',
  mp4: 'video/mp4',
  webm: 'video/webm',
  wasm: 'application/wasm',
  doc: 'application/msword',
  docx: 'application/vnd.openxmlformats-officedocument.wordprocessingml.document',
  xls: 'application/vnd.ms-excel',
  xlsx: 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet',
};

export function guessMimeType(name: string): string {
  const ext = name.includes('.') ? name.split('.').pop()!.toLowerCase() : '';
  return MIME_BY_EXT[ext] ?? 'application/octet-stream';
}

export function isTextMimeType(mimeType: string): boolean {
  const lower = mimeType.toLowerCase().split(';')[0].trim();
  if (!lower) return true;
  if (lower.startsWith('text/')) return true;
  return (
    lower === 'application/json' ||
    lower === 'application/javascript' ||
    lower === 'application/ecmascript' ||
    lower === 'application/xml' ||
    lower === 'application/xhtml+xml' ||
    lower === 'application/x-www-form-urlencoded' ||
    lower === 'application/graphql' ||
    lower === 'image/svg+xml' ||
    lower.includes('json') ||
    lower.includes('xml') ||
    lower.includes('javascript') ||
    lower.includes('ecmascript') ||
    lower.includes('form-urlencoded') ||
    lower.includes('graphql')
  );
}

/** Converts a Playwright URL glob (`*`, `**`, `** /`, `?`) into a RegExp. */
export function globToRegex(glob: string): RegExp {
  let out = '';
  for (let i = 0; i < glob.length; i++) {
    const ch = glob[i];
    if (ch === '*' && glob[i + 1] === '*') {
      if (glob[i + 2] === '/') {
        out += '(?:.*/)?';
        i += 2;
      } else {
        out += '.*';
        i++;
      }
    } else if (ch === '*') {
      out += '[^/]*';
    } else if (ch === '?') {
      out += '.';
    } else if ('/.+^$()[]{}|\\'.includes(ch)) {
      out += '\\' + ch;
    } else {
      out += ch;
    }
  }
  return new RegExp(`^${out}$`);
}

/** Matches a URL string against a string (substring or glob) or RegExp pattern. */
export function matchesStringOrRegexUrl(url: string, pattern: string | RegExp): boolean {
  if (pattern instanceof RegExp) {
    pattern.lastIndex = 0;
    return pattern.test(url);
  }
  if (!pattern.includes('*') && !pattern.includes('?')) {
    return url.includes(pattern);
  }
  const rx = globToRegex(pattern);
  if (rx.test(url)) return true;
  if (pattern.startsWith('/')) {
    try {
      const parsed = new URL(url);
      return rx.test(`${parsed.pathname}${parsed.search}`);
    } catch {
      return false;
    }
  }
  return false;
}

/** Playwright-compatible path segment sanitizer for snapshot/artifact filenames. */
export function sanitizeForFilePath(s: string): string {
  // eslint-disable-next-line no-control-regex
  return s.replace(/[\x00-\x2C\x2E-\x2F\x3A-\x40\x5B-\x60\x7B-\x7F]+/g, '-');
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any
export type EventListenerFn = (...args: any[]) => unknown;

/**
 * Lightweight EventEmitter shared across SDK classes (`CDPSession`, `Worker`, `Page`,
 * `BrowserContext`) to replace hand-rolled listener maps.
 */
export class SimpleEventEmitter {
  private readonly persistent = new Map<string, EventListenerFn[]>();
  private readonly oneShot = new Map<string, EventListenerFn[]>();

  addEventListener(event: string, listener: EventListenerFn, once = false): void {
    const store = once ? this.oneShot : this.persistent;
    let list = store.get(event);
    if (!list) store.set(event, (list = []));
    list.push(listener);
  }

  prependEventListener(event: string, listener: EventListenerFn, once = false): void {
    const store = once ? this.oneShot : this.persistent;
    let list = store.get(event);
    if (!list) store.set(event, (list = []));
    list.unshift(listener);
  }

  removeEventListener(event: string, listener: EventListenerFn): void {
    for (const store of [this.persistent, this.oneShot]) {
      const list = store.get(event);
      if (!list) continue;
      const filtered = list.filter((fn) => fn !== listener);
      if (filtered.length > 0) store.set(event, filtered);
      else store.delete(event);
    }
  }

  removeAllEventListeners(event?: string): void {
    if (event === undefined) {
      this.persistent.clear();
      this.oneShot.clear();
    } else {
      this.persistent.delete(event);
      this.oneShot.delete(event);
    }
  }

  hasListeners(event: string): boolean {
    return (
      (this.persistent.get(event)?.length ?? 0) > 0 ||
      (this.oneShot.get(event)?.length ?? 0) > 0
    );
  }

  hasAnyListeners(events: readonly string[]): boolean {
    return events.some((e) => this.hasListeners(e));
  }

  listenerCount(event: string): number {
    return (this.persistent.get(event)?.length ?? 0) + (this.oneShot.get(event)?.length ?? 0);
  }

  eventNames(): string[] {
    return Array.from(new Set([...this.persistent.keys(), ...this.oneShot.keys()]));
  }

  listenersFor(event: string): EventListenerFn[] {
    return [...(this.persistent.get(event) ?? []), ...(this.oneShot.get(event) ?? [])];
  }

  emitEvent(event: string, args: unknown[], onAfterOnceDrain?: (event: string) => void): void {
    const onceFns = [...(this.oneShot.get(event) ?? [])];
    if (onceFns.length > 0) {
      this.oneShot.delete(event);
      onAfterOnceDrain?.(event);
    }
    const persistentFns = [...(this.persistent.get(event) ?? [])];
    for (const fn of [...onceFns, ...persistentFns]) {
      try {
        fn(...args);
      } catch {
        // A throwing listener must never break other listeners or the feed.
      }
    }
  }

  async emitEventAsync(
    event: string,
    args: unknown[],
    onAfterOnceDrain?: (event: string) => void
  ): Promise<void> {
    const onceFns = [...(this.oneShot.get(event) ?? [])];
    if (onceFns.length > 0) {
      this.oneShot.delete(event);
      onAfterOnceDrain?.(event);
    }
    const persistentFns = [...(this.persistent.get(event) ?? [])];
    for (const fn of [...onceFns, ...persistentFns]) {
      try {
        await Promise.resolve(fn(...args));
      } catch {
        // A throwing listener must never break other listeners or the feed.
      }
    }
  }

  clearAll(): void {
    this.persistent.clear();
    this.oneShot.clear();
  }
}

export interface PollingFeedOptions {
  socketPath: string;
  intervalMs?: number;
  isClosed: () => boolean;
  onStart?: (client: DaemonSocketClient, fromStart: boolean) => Promise<void>;
  onPoll: (client: DaemonSocketClient) => Promise<void>;
  onStateChange?: () => void;
}

/**
 * Shared 100ms polling-feed state machine used for daemon-backed event streams
 * (console, network, frames, workers, service workers).
 */
export class PollingFeed {
  private readonly opts: PollingFeedOptions;
  private feedClient: DaemonSocketClient | null = null;
  private ready: Promise<void> = Promise.resolve();
  private pump: Promise<void> = Promise.resolve();
  private timer: ReturnType<typeof setInterval> | null = null;
  private flushing = false;

  constructor(opts: PollingFeedOptions) {
    this.opts = opts;
  }

  get client(): DaemonSocketClient | null {
    return this.feedClient;
  }

  get active(): boolean {
    return this.feedClient !== null;
  }

  waitReady(): Promise<void> {
    return this.ready;
  }

  ensure(fromStart = false): void {
    if (this.feedClient || this.opts.isClosed()) return;
    const feed = new DaemonSocketClient(this.opts.socketPath);
    this.feedClient = feed;
    this.ready = this.opts.onStart
      ? this.opts.onStart(feed, fromStart).catch(() => undefined)
      : Promise.resolve();
    this.opts.onStateChange?.();
    this.timer = setInterval(() => {
      if (!this.flushing) void this.flush();
    }, this.opts.intervalMs ?? 100);
    (this.timer as { unref?: () => void }).unref?.();
    if (fromStart || !this.opts.onStart) {
      void this.flush();
    }
  }

  flush(): Promise<void> {
    const run = async () => {
      const feed = this.feedClient;
      if (!feed || this.opts.isClosed()) return;
      this.flushing = true;
      try {
        await this.ready;
        if (this.feedClient !== feed || this.opts.isClosed()) return;
        await this.opts.onPoll(feed);
      } finally {
        this.flushing = false;
      }
    };
    this.pump = this.pump.then(run, run).catch(() => undefined);
    return this.pump;
  }

  stop(): void {
    if (this.timer) {
      clearInterval(this.timer);
      this.timer = null;
    }
    const feed = this.feedClient;
    this.feedClient = null;
    this.opts.onStateChange?.();
    feed?.close();
  }
}

export interface SelectorShorthandHost {
  locator(selector: string): Locator;
  isStrictSelectors?(): boolean;
}

export interface SelectorShorthandMethods {
  fill(selector: string, value: string, options?: FillOptions & { strict?: boolean }): Promise<void>;
  click(selector: string, options?: ClickOptions & { strict?: boolean }): Promise<void>;
  dblclick(selector: string, options?: ClickOptions & { strict?: boolean }): Promise<void>;
  focus(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<void>;
  hover(selector: string, options?: HoverOptions & { strict?: boolean }): Promise<void>;
  press(selector: string, key: string, options?: PressOptions & { strict?: boolean }): Promise<void>;
  check(selector: string, options?: ForceTimeoutOptions & { strict?: boolean }): Promise<void>;
  uncheck(selector: string, options?: ForceTimeoutOptions & { strict?: boolean }): Promise<void>;
  setChecked(selector: string, checked: boolean, options?: CheckOptions & { strict?: boolean }): Promise<void>;
  tap(selector: string, options?: TapOptions & { strict?: boolean }): Promise<void>;
  type(
    selector: string,
    text: string,
    options?: { delay?: number; noWaitAfter?: boolean; timeout?: number; strict?: boolean }
  ): Promise<void>;
  dispatchEvent(
    selector: string,
    type: string,
    eventInit?: unknown,
    options?: TimeoutOption & { strict?: boolean }
  ): Promise<void>;
  selectOption(
    selector: string,
    values: string | string[] | SelectOptionInput | SelectOptionInput[] | null,
    options?: SelectOptionOptions & { strict?: boolean }
  ): Promise<string[]>;
  setInputFiles(
    selector: string,
    files: string | string[] | FilePayload | FilePayload[],
    options?: SetInputFilesOptions & { strict?: boolean }
  ): Promise<void>;
  textContent(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<string | null>;
  innerText(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<string>;
  innerHTML(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<string>;
  getAttribute(selector: string, name: string, options?: TimeoutOption & { strict?: boolean }): Promise<string | null>;
  inputValue(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<string>;
  isVisible(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean>;
  isHidden(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean>;
  isEnabled(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean>;
  isDisabled(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean>;
  isChecked(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean>;
  isEditable(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean>;
}

function targetLoc(host: SelectorShorthandHost, selector: string, options?: { strict?: boolean }): Locator {
  const loc = host.locator(selector);
  const strict = options?.strict ?? host.isStrictSelectors?.() ?? false;
  return strict ? loc : loc.first();
}

/**
 * Strips `strict` (consumed by `targetLoc`) while preserving all own and inherited enumerable
 * properties (including own `__proto__`) so downstream `assertSupportedOptions()` still catches
 * unsupported keys.
 */
export function withoutStrict<T extends { strict?: boolean }>(options?: T): Omit<T, 'strict'> | undefined {
  if (!options || typeof options !== 'object') return options;
  if (!('strict' in options)) return options;
  const copy: Record<string, unknown> = {};
  const rec = options as Record<string, unknown>;
  const keys = new Set<string>(Object.keys(rec));
  for (const k in rec) keys.add(k);
  for (const k of keys) {
    if (k === 'strict') continue;
    Object.defineProperty(copy, k, {
      value: rec[k],
      enumerable: true,
      configurable: true,
      writable: true,
    });
  }
  return copy as Omit<T, 'strict'>;
}

/**
 * Installs the Playwright selector-shorthand methods directly onto `proto` as own
 * properties so both `PageImpl` and `FrameImpl` share one implementation and `instrumentApi`
 * wraps every method cleanly.
 */
export function installSelectorShorthands(proto: SelectorShorthandHost): void {
  const methods: SelectorShorthandMethods = {
    async fill(selector, value, options) {
      await targetLoc(this as unknown as SelectorShorthandHost, selector, options).fill(value, withoutStrict(options));
    },
    async click(selector, options) {
      await targetLoc(this as unknown as SelectorShorthandHost, selector, options).click(withoutStrict(options));
    },
    async dblclick(selector, options) {
      await targetLoc(this as unknown as SelectorShorthandHost, selector, options).dblclick(withoutStrict(options));
    },
    async focus(selector, options) {
      await targetLoc(this as unknown as SelectorShorthandHost, selector, options).focus(withoutStrict(options));
    },
    async hover(selector, options) {
      await targetLoc(this as unknown as SelectorShorthandHost, selector, options).hover(withoutStrict(options));
    },
    async press(selector, key, options) {
      await targetLoc(this as unknown as SelectorShorthandHost, selector, options).press(key, withoutStrict(options));
    },
    async check(selector, options) {
      await targetLoc(this as unknown as SelectorShorthandHost, selector, options).check(withoutStrict(options));
    },
    async uncheck(selector, options) {
      await targetLoc(this as unknown as SelectorShorthandHost, selector, options).uncheck(withoutStrict(options));
    },
    async setChecked(selector, checked, options) {
      await targetLoc(this as unknown as SelectorShorthandHost, selector, options).setChecked(
        checked,
        withoutStrict(options)
      );
    },
    async tap(selector, options) {
      await targetLoc(this as unknown as SelectorShorthandHost, selector, options).tap(withoutStrict(options));
    },
    async type(selector, text, options) {
      await targetLoc(this as unknown as SelectorShorthandHost, selector, options).type(text, withoutStrict(options));
    },
    async dispatchEvent(selector, type, eventInit, options) {
      await targetLoc(this as unknown as SelectorShorthandHost, selector, options).dispatchEvent(
        type,
        eventInit,
        withoutStrict(options)
      );
    },
    async selectOption(selector, values, options) {
      return targetLoc(this as unknown as SelectorShorthandHost, selector, options).selectOption(
        values === null ? [] : values,
        withoutStrict(options)
      );
    },
    async setInputFiles(selector, files, options) {
      await targetLoc(this as unknown as SelectorShorthandHost, selector, options).setInputFiles(
        files,
        withoutStrict(options)
      );
    },
    async textContent(selector, options) {
      return targetLoc(this as unknown as SelectorShorthandHost, selector, options).textContent(withoutStrict(options));
    },
    async innerText(selector, options) {
      return targetLoc(this as unknown as SelectorShorthandHost, selector, options).innerText(withoutStrict(options));
    },
    async innerHTML(selector, options) {
      return targetLoc(this as unknown as SelectorShorthandHost, selector, options).innerHTML(withoutStrict(options));
    },
    async getAttribute(selector, name, options) {
      return targetLoc(this as unknown as SelectorShorthandHost, selector, options).getAttribute(
        name,
        withoutStrict(options)
      );
    },
    async inputValue(selector, options) {
      return targetLoc(this as unknown as SelectorShorthandHost, selector, options).inputValue(withoutStrict(options));
    },
    async isVisible(selector, options) {
      return targetLoc(this as unknown as SelectorShorthandHost, selector, options).isVisible(withoutStrict(options));
    },
    async isHidden(selector, options) {
      return targetLoc(this as unknown as SelectorShorthandHost, selector, options).isHidden(withoutStrict(options));
    },
    async isEnabled(selector, options) {
      return targetLoc(this as unknown as SelectorShorthandHost, selector, options).isEnabled(withoutStrict(options));
    },
    async isDisabled(selector, options) {
      return targetLoc(this as unknown as SelectorShorthandHost, selector, options).isDisabled(withoutStrict(options));
    },
    async isChecked(selector, options) {
      return targetLoc(this as unknown as SelectorShorthandHost, selector, options).isChecked(withoutStrict(options));
    },
    async isEditable(selector, options) {
      return targetLoc(this as unknown as SelectorShorthandHost, selector, options).isEditable(withoutStrict(options));
    },
  };
  Object.assign(proto, methods);
}
