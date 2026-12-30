import fs from 'node:fs/promises';
import path from 'node:path';
import { abortableDelay, isTestAbortedError, TimeoutError, type DaemonSocketClient } from './ipc.ts';
import {
  BROWSER_SERIALIZE_RESULT_EXPR,
  canWrapAsExpression,
  decodeEvaluateResult,
} from './evaluateCodec.ts';
import { selectorToSteps } from './locator.ts';
import { serializeEvaluateArg } from './serializeArg.ts';
import { guessMimeType, normalizeFnSource } from './utils.ts';
export { normalizeFnSource };
import type {
  ClickOptions,
  ElementHandle,
  ElementState,
  FilePayload,
  ForceTimeoutOptions,
  Frame,
  HoverOptions,
  JSHandle,
  KeyModifier,
  LocatorChainPayload,
  Page,
  PressOptions,
  ScreenshotOptions,
  SelectOptionInput,
  TimeoutOption,
  WaitForSelectorOptions,
} from './types.ts';

export const HANDLE_BRAND = Symbol.for('playright.JSHandleImpl');

export interface RemoteHandleDescriptor {
  handle_id?: string | null;
  is_element: boolean;
  js_type: string;
  subtype?: string | null;
  preview: string;
  value?: unknown;
  unserializable_value?: string | null;
  frame_id?: string | null;
}

export interface HandlePropertyEntry {
  name: string;
  descriptor: RemoteHandleDescriptor;
}

export type HandleArgWire =
  | { kind: 'value'; value: unknown }
  | { kind: 'handle'; handle_id: string }
  | { kind: 'undefined' };

export interface HandleHost {
  readonly client: DaemonSocketClient;
  readonly sessionId: string;
  page(): Page;
  defaultTimeout(): number;
  strictSelectors?(): boolean;
  waitDialogReady(): Promise<void>;
  syncUrlBestEffort(): Promise<void>;
  resolveFrameById(frameId?: string | null): Frame | null;
  resolveContentFrame(info: { name?: string; id?: string; src?: string }): Promise<Frame | null>;
}

export function isJSHandleLike(val: unknown): val is RemoteJSHandleImpl<unknown> {
  return (
    val instanceof RemoteJSHandleImpl ||
    (typeof val === 'object' &&
      val !== null &&
      (val as Record<symbol, unknown>)[HANDLE_BRAND] === true)
  );
}

export function containsJSHandle(val: unknown, seen = new Set<unknown>()): boolean {
  if (isJSHandleLike(val)) return true;
  if (!val || typeof val !== 'object') return false;
  if (seen.has(val)) return false;
  seen.add(val);
  if (Array.isArray(val)) {
    return val.some((item) => containsJSHandle(item, seen));
  }
  const proto = Object.getPrototypeOf(val);
  if (proto === Object.prototype || proto === null) {
    for (const v of Object.values(val as Record<string, unknown>)) {
      if (containsJSHandle(v, seen)) return true;
    }
  }
  return false;
}

function decodeUnserializable(raw: string): unknown {
  switch (raw) {
    case 'NaN':
      return Number.NaN;
    case 'Infinity':
      return Number.POSITIVE_INFINITY;
    case '-Infinity':
      return Number.NEGATIVE_INFINITY;
    case '-0':
      return -0;
    default:
      if (raw.endsWith('n')) {
        try {
          return BigInt(raw.slice(0, -1));
        } catch {
          return raw;
        }
      }
      return raw;
  }
}

function unwrapReturnByValue<R>(payload: unknown): R {
  if (payload && typeof payload === 'object') {
    const rec = payload as { value?: R; undefined?: boolean; unserializable_value?: string };
    if (rec.undefined) {
      return undefined as R;
    }
    if (typeof rec.unserializable_value === 'string') {
      return decodeUnserializable(rec.unserializable_value) as R;
    }
    if ('value' in rec) {
      return rec.value as R;
    }
  }
  return payload as R;
}

function marshalSingleArg(
  arg: unknown
): { wireArgs: HandleArgWire[]; needsHydration: boolean; tree?: unknown } {
  if (arg === undefined) {
    return { wireArgs: [], needsHydration: false };
  }
  if (isJSHandleLike(arg)) {
    arg.assertNotDisposed();
    if (arg.handleId !== null) {
      return {
        wireArgs: [{ kind: 'handle', handle_id: arg.handleId }],
        needsHydration: false,
      };
    }
    return {
      wireArgs:
        arg.localValue === undefined
          ? [{ kind: 'undefined' }]
          : [{ kind: 'value', value: arg.localValue }],
      needsHydration: false,
    };
  }
  if (!containsJSHandle(arg)) {
    return {
      wireArgs: [{ kind: 'value', value: arg }],
      needsHydration: false,
    };
  }

  // Extract nested JSHandles into positional handle args and replace with `{ __pr_href: idx }`.
  const handleArgs: HandleArgWire[] = [];
  const walk = (v: unknown): unknown => {
    if (isJSHandleLike(v)) {
      v.assertNotDisposed();
      if (v.handleId !== null) {
        const idx = handleArgs.length;
        handleArgs.push({ kind: 'handle', handle_id: v.handleId });
        return { __pr_href: idx };
      }
      return v.localValue;
    }
    if (Array.isArray(v)) {
      return v.map(walk);
    }
    if (v && typeof v === 'object') {
      const proto = Object.getPrototypeOf(v);
      if (proto === Object.prototype || proto === null) {
        const out: Record<string, unknown> = {};
        for (const [k, item] of Object.entries(v as Record<string, unknown>)) {
          out[k] = walk(item);
        }
        return out;
      }
    }
    return v;
  };
  const tree = walk(arg);
  return {
    wireArgs: [{ kind: 'value', value: tree }, ...handleArgs],
    needsHydration: true,
    tree,
  };
}

const HYDRATE_HELPER_SRC = `const __prHydrate = (v, handles) => {
  if (!v || typeof v !== 'object') return v;
  if ('__pr_href' in v && Object.keys(v).length === 1) return handles[v.__pr_href];
  if (Array.isArray(v)) return v.map((x) => __prHydrate(x, handles));
  const out = {};
  for (const [k, val] of Object.entries(v)) out[k] = __prHydrate(val, handles);
  return out;
};`;

function buildFnSource(fn: ((...args: any[]) => unknown) | string): string {
  return typeof fn === 'function' ? normalizeFnSource(fn.toString()) : fn;
}

const ELEMENT_VISIBILITY_FN = `function() {
  if (!this || !this.isConnected) return false;
  const style = window.getComputedStyle(this);
  if (!style || style.visibility === 'hidden' || style.visibility === 'collapse' || style.display === 'none') {
    return false;
  }
  const rect = this.getBoundingClientRect();
  return rect.width > 0 && rect.height > 0;
}`;

const ELEMENT_ENABLED_FN = `function() {
  if (!this || !this.isConnected) return false;
  if (this.disabled === true) return false;
  if (this.getAttribute && this.getAttribute('aria-disabled') === 'true') return false;
  let parent = this.parentElement;
  while (parent) {
    if (parent.tagName === 'FIELDSET' && parent.disabled) {
      const legend = parent.querySelector(':scope > legend');
      if (!legend || !legend.contains(this)) return false;
    }
    parent = parent.parentElement;
  }
  return true;
}`;

const ELEMENT_EDITABLE_FN = `function() {
  if (!this || !this.isConnected) return false;
  const tag = this.tagName;
  if (tag === 'INPUT' || tag === 'TEXTAREA') {
    if (this.disabled || this.readOnly) return false;
    if (tag === 'INPUT') {
      const t = (this.type || 'text').toLowerCase();
      if (['button', 'submit', 'reset', 'image', 'checkbox', 'radio', 'file', 'hidden'].includes(t)) {
        return false;
      }
    }
    return true;
  }
  if (this.isContentEditable) return true;
  return false;
}`;

const ELEMENT_CHECKED_FN = `function() {
  if (!this || !this.isConnected) throw new Error('Element is not attached to the DOM');
  if (this.tagName === 'INPUT' && (this.type === 'checkbox' || this.type === 'radio')) {
    return Boolean(this.checked);
  }
  const role = (this.getAttribute && this.getAttribute('role')) || '';
  if (role === 'checkbox' || role === 'radio' || role === 'switch') {
    return this.getAttribute('aria-checked') === 'true';
  }
  throw new Error('Not a checkbox or radio button');
}`;

const ELEMENT_FILL_FN = `function(value) {
  if (!this || !this.isConnected) throw new Error('Element is not attached to the DOM');
  const tag = this.tagName;
  if (tag === 'INPUT' || tag === 'TEXTAREA') {
    if (this.disabled) throw new Error('Element is disabled');
    if (this.readOnly) throw new Error('Element is readonly');
    this.focus();
    const proto = tag === 'INPUT' ? window.HTMLInputElement.prototype : window.HTMLTextAreaElement.prototype;
    const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
    if (setter) setter.call(this, value);
    else this.value = value;
    this.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
    this.dispatchEvent(new Event('change', { bubbles: true }));
    return;
  }
  if (this.isContentEditable) {
    this.focus();
    this.textContent = value;
    this.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
    return;
  }
  throw new Error('Element is not an <input>, <textarea> or [contenteditable] element');
}`;

const ELEMENT_SELECT_OPTION_FN = `function(specs, values) {
  if (!this || !this.isConnected) throw new Error('Element is not attached to the DOM');
  if (this.tagName !== 'SELECT') throw new Error('Element is not a <select> element');
  const options = Array.from(this.options || []);
  const selected = [];
  const toMatch = [];
  for (const v of values) toMatch.push({ value: v });
  for (const s of specs) toMatch.push(s);
  const matched = new Set();
  for (const spec of toMatch) {
    let found = null;
    if (spec.index !== undefined && spec.index !== null) {
      found = options[spec.index] || null;
    } else if (spec.value !== undefined && spec.value !== null) {
      found = options.find((o) => o.value === spec.value) || null;
    } else if (spec.label !== undefined && spec.label !== null) {
      found = options.find((o) => o.label === spec.label || (o.textContent || '').trim() === spec.label) || null;
    }
    if (found) matched.add(found);
  }
  let picked = false;
  for (const opt of options) {
    if (this.multiple) {
      opt.selected = matched.has(opt);
    } else if (matched.has(opt) && !picked) {
      opt.selected = true;
      picked = true;
    } else {
      opt.selected = false;
    }
  }
  for (const opt of options) {
    if (opt.selected) selected.push(opt.value);
  }
  this.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
  this.dispatchEvent(new Event('change', { bubbles: true }));
  return selected;
}`;

const ELEMENT_SET_INPUT_FILES_FN = `function(payloads) {
  let input = this;
  if (!input || !input.isConnected) return 'Element is not attached to the DOM';
  if (input.nodeName !== 'INPUT') {
    const label = input.closest && input.closest('label');
    if (label && label.control) input = label.control;
  }
  if (input.nodeName !== 'INPUT') return 'Node is not an HTMLInputElement';
  if ((input.getAttribute('type') || '').toLowerCase() !== 'file') return 'Not an input[type=file] element';
  if (!input.multiple && payloads.length > 1) return 'Non-multiple file input can only accept single file';
  const dt = new DataTransfer();
  for (const p of payloads) {
    const bytes = Uint8Array.from(atob(p.buffer), (c) => c.charCodeAt(0));
    dt.items.add(new File([bytes], p.name, { type: p.mimeType }));
  }
  input.files = dt.files;
  input.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
  input.dispatchEvent(new Event('change', { bubbles: true }));
  return null;
}`;

export class RemoteJSHandleImpl<T = unknown> implements JSHandle<T> {
  readonly [HANDLE_BRAND] = true;
  protected readonly host: HandleHost | null;
  protected readonly fallbackPage: {
    evaluate<R, Arg = unknown>(fn: ((arg: Arg) => R | Promise<R>) | string, arg?: Arg): Promise<R>;
  } | null;
  readonly handleId: string | null;
  readonly frameId: string | null;
  readonly localValue: T;
  readonly localUnserializable: boolean;
  readonly unserializableValue: string | null;
  protected readonly preview: string;
  protected disposed = false;

  constructor(opts: {
    host?: HandleHost | null;
    fallbackPage?: {
      evaluate<R, Arg = unknown>(fn: ((arg: Arg) => R | Promise<R>) | string, arg?: Arg): Promise<R>;
    } | null;
    handleId?: string | null;
    frameId?: string | null;
    localValue?: T;
    localUnserializable?: boolean;
    unserializableValue?: string | null;
    preview?: string;
  }) {
    this.host = opts.host ?? null;
    this.fallbackPage = opts.fallbackPage ?? null;
    this.handleId = opts.handleId ?? null;
    this.frameId = opts.frameId ?? null;
    this.localValue = opts.localValue as T;
    this.localUnserializable = !!opts.localUnserializable;
    this.unserializableValue = opts.unserializableValue ?? null;
    this.preview =
      opts.preview ??
      (this.localUnserializable ? 'JSHandle@object' : `JSHandle@${String(this.localValue)}`);
  }

  assertNotDisposed(): void {
    if (this.disposed) {
      throw new Error('JSHandle is disposed!');
    }
  }

  async jsonValue(): Promise<T> {
    this.assertNotDisposed();
    if (this.unserializableValue !== null) {
      return decodeUnserializable(this.unserializableValue) as T;
    }
    if (this.handleId === null) {
      if (this.localUnserializable) {
        throw new Error('JSHandle.jsonValue: value is not JSON-serializable');
      }
      return this.localValue;
    }
    if (!this.host) {
      throw new Error('JSHandle.jsonValue: missing handle host');
    }
    const resp = await this.host.client.send(this.host.sessionId, 'call_on_handle', {
      handle_id: this.handleId,
      function_declaration: 'function() { return this; }',
      args: [],
      return_by_value: true,
      await_promise: false,
    });
    return unwrapReturnByValue<T>(resp.data?.payload);
  }

  async dispose(): Promise<void> {
    if (this.disposed) return;
    this.disposed = true;
    if (this.handleId !== null && this.host) {
      await this.host.client
        .send(this.host.sessionId, 'release_handle', { handle_id: this.handleId })
        .catch(() => {});
    }
  }

  async evaluate<R, Arg = unknown>(
    fn: ((value: T, arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R> {
    this.assertNotDisposed();
    const fnSrc = buildFnSource(fn);
    if (this.handleId !== null && this.host) {
      const { wireArgs, needsHydration } = marshalSingleArg(arg);
      const functionDeclaration = needsHydration
        ? `async function(__tree, ...__handles) { ${HYDRATE_HELPER_SRC} const __v = await (${fnSrc})(this, __prHydrate(__tree, __handles)); return (${BROWSER_SERIALIZE_RESULT_EXPR})(__v); }`
        : wireArgs.length > 0
          ? `async function(__arg) { const __v = await (${fnSrc})(this, __arg); return (${BROWSER_SERIALIZE_RESULT_EXPR})(__v); }`
          : `async function() { const __v = await (${fnSrc})(this); return (${BROWSER_SERIALIZE_RESULT_EXPR})(__v); }`;
      const resp = await this.host.client.send(this.host.sessionId, 'call_on_handle', {
        handle_id: this.handleId,
        function_declaration: functionDeclaration,
        args: wireArgs,
        return_by_value: true,
        await_promise: true,
      });
      if (!resp.page_url) await this.host.syncUrlBestEffort();
      return decodeEvaluateResult(unwrapReturnByValue<unknown>(resp.data?.payload)) as R;
    }

    if (this.localUnserializable) {
      throw new Error('JSHandle.evaluate: value is not JSON-serializable');
    }
    if (this.host) {
      const { wireArgs, needsHydration } = marshalSingleArg(arg);
      const selfArg: HandleArgWire =
        this.localValue === undefined
          ? { kind: 'undefined' }
          : { kind: 'value', value: this.localValue };
      const expression = needsHydration
        ? `async (__self, __tree, ...__handles) => { ${HYDRATE_HELPER_SRC} const __v = await (${fnSrc})(__self, __prHydrate(__tree, __handles)); return (${BROWSER_SERIALIZE_RESULT_EXPR})(__v); }`
        : wireArgs.length > 0
          ? `async (__self, __arg) => { const __v = await (${fnSrc})(__self, __arg); return (${BROWSER_SERIALIZE_RESULT_EXPR})(__v); }`
          : `async (__self) => { const __v = await (${fnSrc})(__self); return (${BROWSER_SERIALIZE_RESULT_EXPR})(__v); }`;
      const resp = await this.host.client.send(this.host.sessionId, 'eval_handle', {
        expression,
        args: [selfArg, ...wireArgs],
        return_by_value: true,
        await_promise: true,
        frame_id: this.frameId ?? undefined,
      });
      return decodeEvaluateResult(unwrapReturnByValue<unknown>(resp.data?.payload)) as R;
    }
    if (this.fallbackPage) {
      const selfLit = serializeEvaluateArg(this.localValue);
      const serializedArgs =
        arg !== undefined ? `${selfLit}, ${serializeEvaluateArg(arg)}` : selfLit;
      return this.fallbackPage.evaluate<R>(`((${fnSrc})(${serializedArgs}))`);
    }
    throw new Error('JSHandle.evaluate: handle has no page host');
  }

  async evaluateHandle<R, Arg = unknown>(
    fn: ((value: T, arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<JSHandle<Awaited<R>>> {
    this.assertNotDisposed();
    const fnSrc = buildFnSource(fn);
    if (this.handleId !== null && this.host) {
      const { wireArgs, needsHydration } = marshalSingleArg(arg);
      const functionDeclaration = needsHydration
        ? `function(__tree, ...__handles) { ${HYDRATE_HELPER_SRC} return (${fnSrc})(this, __prHydrate(__tree, __handles)); }`
        : wireArgs.length > 0
          ? `function(__arg) { return (${fnSrc})(this, __arg); }`
          : `function() { return (${fnSrc})(this); }`;
      const resp = await this.host.client.send(this.host.sessionId, 'call_on_handle', {
        handle_id: this.handleId,
        function_declaration: functionDeclaration,
        args: wireArgs,
        return_by_value: false,
        await_promise: true,
      });
      return createHandleFromDescriptor<Awaited<R>>(
        this.host,
        resp.data?.payload as RemoteHandleDescriptor
      );
    }

    if (this.localUnserializable) {
      throw new Error('JSHandle.evaluateHandle: value is not JSON-serializable');
    }
    if (this.host) {
      const { wireArgs, needsHydration } = marshalSingleArg(arg);
      const selfArg: HandleArgWire =
        this.localValue === undefined
          ? { kind: 'undefined' }
          : { kind: 'value', value: this.localValue };
      const expression = needsHydration
        ? `(__self, __tree, ...__handles) => { ${HYDRATE_HELPER_SRC} return (${fnSrc})(__self, __prHydrate(__tree, __handles)); }`
        : wireArgs.length > 0
          ? `(__self, __arg) => (${fnSrc})(__self, __arg)`
          : `(__self) => (${fnSrc})(__self)`;
      const resp = await this.host.client.send(this.host.sessionId, 'eval_handle', {
        expression,
        args: [selfArg, ...wireArgs],
        return_by_value: false,
        await_promise: true,
        frame_id: this.frameId ?? undefined,
      });
      return createHandleFromDescriptor<Awaited<R>>(
        this.host,
        resp.data?.payload as RemoteHandleDescriptor
      );
    }
    const val = await this.evaluate<Awaited<R>, Arg>(fn as any, arg);
    return new RemoteJSHandleImpl<Awaited<R>>({
      fallbackPage: this.fallbackPage,
      localValue: val,
    });
  }

  async getProperty(propertyName: string): Promise<JSHandle<unknown>> {
    this.assertNotDisposed();
    if (this.handleId !== null && this.host) {
      const resp = await this.host.client.send(this.host.sessionId, 'call_on_handle', {
        handle_id: this.handleId,
        function_declaration: 'function(k) { return this == null ? undefined : this[k]; }',
        args: [{ kind: 'value', value: propertyName }],
        return_by_value: false,
        await_promise: false,
      });
      return createHandleFromDescriptor(this.host, resp.data?.payload as RemoteHandleDescriptor);
    }
    if (this.localUnserializable) {
      throw new Error('JSHandle.getProperty: value is not JSON-serializable');
    }
    const propVal =
      this.localValue !== null && this.localValue !== undefined
        ? (this.localValue as Record<string, unknown>)[propertyName]
        : undefined;
    return new RemoteJSHandleImpl({
      host: this.host,
      fallbackPage: this.fallbackPage,
      localValue: propVal,
    });
  }

  async getProperties(): Promise<Map<string, JSHandle<unknown>>> {
    this.assertNotDisposed();
    if (this.handleId !== null && this.host) {
      const resp = await this.host.client.send(this.host.sessionId, 'get_handle_properties', {
        handle_id: this.handleId,
      });
      const entries = (resp.data?.payload as HandlePropertyEntry[]) ?? [];
      const map = new Map<string, JSHandle<unknown>>();
      for (const entry of entries) {
        map.set(entry.name, createHandleFromDescriptor(this.host, entry.descriptor));
      }
      return map;
    }
    if (this.localUnserializable) {
      throw new Error('JSHandle.getProperties: value is not JSON-serializable');
    }
    const map = new Map<string, JSHandle<unknown>>();
    if (this.localValue !== null && typeof this.localValue === 'object') {
      for (const [k, v] of Object.entries(this.localValue as Record<string, unknown>)) {
        map.set(
          k,
          new RemoteJSHandleImpl({
            host: this.host,
            fallbackPage: this.fallbackPage,
            localValue: v,
          })
        );
      }
    }
    return map;
  }

  asElement(): ElementHandle | null {
    return null;
  }

  toString(): string {
    if (this.disposed) return 'JSHandle@disposed';
    return this.preview;
  }
}

export class ElementHandleImpl<T = any> extends RemoteJSHandleImpl<T> implements ElementHandle<T> {
  private requireHost(method: string): { host: HandleHost; handleId: string } {
    this.assertNotDisposed();
    if (!this.host || !this.handleId) {
      throw new Error(`elementHandle.${method}: ElementHandle is not bound to a remote element`);
    }
    return { host: this.host, handleId: this.handleId };
  }

  override asElement(): ElementHandle | null {
    return this;
  }

  private async callSelf<R>(
    fnDecl: string,
    args: HandleArgWire[] = [],
    awaitPromise = false
  ): Promise<R> {
    const { host, handleId } = this.requireHost('call');
    const resp = await host.client.send(host.sessionId, 'call_on_handle', {
      handle_id: handleId,
      function_declaration: fnDecl,
      args,
      return_by_value: true,
      await_promise: awaitPromise,
    });
    return unwrapReturnByValue<R>(resp.data?.payload);
  }

  async $(selector: string, options?: { strict?: boolean }): Promise<ElementHandle | null> {
    const { host, handleId } = this.requireHost('$');
    return queryHandleOnHost(host, selector, {
      parentHandleId: handleId,
      strict: options?.strict ?? host.strictSelectors?.() ?? false,
    });
  }

  async $$(selector: string): Promise<ElementHandle[]> {
    const { host, handleId } = this.requireHost('$$');
    return queryHandlesOnHost(host, selector, { parentHandleId: handleId });
  }

  async $eval<R, Arg = unknown>(
    selector: string,
    pageFunction: ((element: any, arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R> {
    const { host, handleId } = this.requireHost('$eval');
    return dollarEvalOnHost<R, Arg>(host, selector, pageFunction, arg, {
      parentHandleId: handleId,
      frameId: this.frameId ?? undefined,
    });
  }

  async $$eval<R, Arg = unknown>(
    selector: string,
    pageFunction: ((elements: any[], arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R> {
    const { host, handleId } = this.requireHost('$$eval');
    return doubleDollarEvalOnHost<R, Arg>(host, selector, pageFunction, arg, {
      parentHandleId: handleId,
      frameId: this.frameId ?? undefined,
    });
  }

  async waitForSelector(
    selector: string,
    options?: WaitForSelectorOptions
  ): Promise<ElementHandle | null> {
    const { host, handleId } = this.requireHost('waitForSelector');
    return waitForSelectorOnHost(host, selector, options, {
      parentHandleId: handleId,
      frameId: this.frameId ?? undefined,
    });
  }

  async scrollIntoViewIfNeeded(_options?: TimeoutOption): Promise<void> {
    this.requireHost('scrollIntoViewIfNeeded');
    await this.callSelf(
      `function() {
        if (!this.isConnected) throw new Error('Element is not attached to the DOM');
        const r = this.getBoundingClientRect();
        const inView = r.top >= 0 && r.left >= 0 && r.bottom <= window.innerHeight && r.right <= window.innerWidth;
        if (!inView) this.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
      }`
    );
  }

  private async ancestorFrameOffset(): Promise<{ x: number; y: number }> {
    if (!this.frameId || this.frameId === 'main') {
      return { x: 0, y: 0 };
    }
    const owner = await this.ownerFrame();
    if (!owner || !owner.parentFrame()) {
      return { x: 0, y: 0 };
    }
    let ox = 0;
    let oy = 0;
    let cur: Frame | null = owner;
    while (cur && cur.parentFrame()) {
      const parent = cur.parentFrame()!;
      const fname = cur.name();
      const furl = cur.url();
      let found: { x: number; y: number } | null = null;
      try {
        const iframes = await parent.$$('iframe, frame');
        try {
          for (const el of iframes) {
            const matches = await el.evaluate(
              (node: any, spec: { name: string; url: string }) => {
                const n = node.getAttribute('name') || '';
                const id = node.id || '';
                const src = node.getAttribute('src') || '';
                if (spec.name && (n === spec.name || id === spec.name)) return true;
                if (spec.url && src && (spec.url === src || spec.url.endsWith(src))) return true;
                try {
                  if (spec.url && node.contentWindow?.location?.href === spec.url) return true;
                } catch {}
                return false;
              },
              { name: fname, url: furl }
            );
            if (matches) {
              const r = await el.evaluate((node: any) => {
                const rect = node.getBoundingClientRect();
                const cs = window.getComputedStyle(node);
                const bl = parseFloat(cs.borderLeftWidth) || 0;
                const bt = parseFloat(cs.borderTopWidth) || 0;
                const pl = parseFloat(cs.paddingLeft) || 0;
                const pt = parseFloat(cs.paddingTop) || 0;
                return { x: rect.x + bl + pl, y: rect.y + bt + pt };
              });
              found = r;
              break;
            }
          }
        } finally {
          await Promise.all(iframes.map((el) => el.dispose().catch(() => {})));
        }
      } catch {
        // Best-effort ancestor iframe offset lookup
      }
      if (found) {
        ox += found.x;
        oy += found.y;
      }
      cur = parent;
    }
    return { x: ox, y: oy };
  }

  async boundingBox(): Promise<{ x: number; y: number; width: number; height: number } | null> {
    this.requireHost('boundingBox');
    const local = await this.callSelf<{
      x: number;
      y: number;
      width: number;
      height: number;
      reachedTop: boolean;
    } | null>(
      `function() {
        if (!this.isConnected) return null;
        const r = this.getBoundingClientRect();
        if (r.width === 0 && r.height === 0) return null;
        let ox = 0;
        let oy = 0;
        let reachedTop = true;
        try {
          let win = this.ownerDocument && this.ownerDocument.defaultView ? this.ownerDocument.defaultView : window;
          while (win && win !== win.top) {
            const fe = win.frameElement;
            if (!fe) { reachedTop = false; break; }
            const fr = fe.getBoundingClientRect();
            const cs = win.parent.getComputedStyle(fe);
            ox += fr.left + (parseFloat(cs.borderLeftWidth) || 0) + (parseFloat(cs.paddingLeft) || 0);
            oy += fr.top + (parseFloat(cs.borderTopWidth) || 0) + (parseFloat(cs.paddingTop) || 0);
            win = win.parent;
          }
        } catch {
          reachedTop = false;
        }
        return { x: r.x + ox, y: r.y + oy, width: r.width, height: r.height, reachedTop };
      }`
    );
    if (!local) return null;
    if (!local.reachedTop) {
      const extra = await this.ancestorFrameOffset();
      return {
        x: local.x + extra.x,
        y: local.y + extra.y,
        width: local.width,
        height: local.height,
      };
    }
    return { x: local.x, y: local.y, width: local.width, height: local.height };
  }

  private async clickPoint(
    method: string,
    options?: { force?: boolean; timeout?: number }
  ): Promise<{ x: number; y: number }> {
    const { host } = this.requireHost(method);
    const timeout = options?.timeout ?? host.defaultTimeout();
    const deadline = timeout === 0 ? Infinity : Date.now() + timeout;
    while (true) {
      if (!options?.force) {
        const visible = await this.isVisible();
        const enabled = await this.isEnabled();
        if (visible && enabled) {
          await this.scrollIntoViewIfNeeded();
          const box = await this.boundingBox();
          if (box && box.width > 0 && box.height > 0) {
            return { x: box.x + box.width / 2, y: box.y + box.height / 2 };
          }
        }
      } else {
        await this.scrollIntoViewIfNeeded();
        const box = await this.boundingBox();
        if (box) {
          return { x: box.x + box.width / 2, y: box.y + box.height / 2 };
        }
      }
      if (Date.now() >= deadline) {
        throw new TimeoutError(`elementHandle.${method}: Timeout ${timeout}ms exceeded`);
      }
      await abortableDelay(Number.isFinite(deadline) ? Math.min(25, Math.max(1, deadline - Date.now())) : 25);
    }
  }

  private async withModifiers(modifiers: KeyModifier[] | undefined, fn: () => Promise<void>): Promise<void> {
    const page = this.host!.page();
    const mods = modifiers ?? [];
    for (const m of mods) {
      await page.keyboard.down(m);
    }
    try {
      await fn();
    } finally {
      for (let i = mods.length - 1; i >= 0; i--) {
        await page.keyboard.up(mods[i]);
      }
    }
  }

  async click(options?: ClickOptions): Promise<void> {
    const { host } = this.requireHost('click');
    const pt = await this.clickPoint('click', options);
    await this.withModifiers(options?.modifiers, async () => {
      await host.page().mouse.click(pt.x, pt.y, {
        button: options?.button ?? 'left',
        clickCount: options?.clickCount ?? 1,
        delay: options?.delay,
      });
    });
  }

  async dblclick(options?: ClickOptions): Promise<void> {
    const { host } = this.requireHost('dblclick');
    const pt = await this.clickPoint('dblclick', options);
    await this.withModifiers(options?.modifiers, async () => {
      await host.page().mouse.dblclick(pt.x, pt.y, {
        button: options?.button ?? 'left',
        delay: options?.delay,
      });
    });
  }

  async hover(options?: HoverOptions): Promise<void> {
    const { host } = this.requireHost('hover');
    const pt = await this.clickPoint('hover', options);
    await this.withModifiers(options?.modifiers, async () => {
      await host.page().mouse.move(pt.x, pt.y);
    });
  }

  async fill(value: string, _options?: TimeoutOption): Promise<void> {
    this.requireHost('fill');
    await this.callSelf(ELEMENT_FILL_FN, [{ kind: 'value', value }]);
  }

  async focus(): Promise<void> {
    this.requireHost('focus');
    await this.callSelf(`function() {
      if (!this.isConnected) throw new Error('Element is not attached to the DOM');
      this.focus();
    }`);
  }

  async blur(): Promise<void> {
    this.requireHost('blur');
    await this.callSelf(`function() {
      if (!this.isConnected) throw new Error('Element is not attached to the DOM');
      this.blur();
    }`);
  }

  async type(text: string, options?: { delay?: number; timeout?: number }): Promise<void> {
    const { host } = this.requireHost('type');
    await this.focus();
    await host.page().keyboard.type(text, { delay: options?.delay });
  }

  async press(key: string, _options?: PressOptions): Promise<void> {
    const { host } = this.requireHost('press');
    await this.focus();
    await host.page().keyboard.press(key);
  }

  async check(options?: ForceTimeoutOptions): Promise<void> {
    this.requireHost('check');
    if (await this.isChecked()) return;
    await this.click({ force: options?.force, timeout: options?.timeout });
    if (!(await this.isChecked())) {
      await this.callSelf(`function() {
        if (this.tagName === 'INPUT') {
          this.checked = true;
          this.dispatchEvent(new Event('input', { bubbles: true }));
          this.dispatchEvent(new Event('change', { bubbles: true }));
        }
      }`);
    }
  }

  async uncheck(options?: ForceTimeoutOptions): Promise<void> {
    this.requireHost('uncheck');
    if (!(await this.isChecked())) return;
    await this.click({ force: options?.force, timeout: options?.timeout });
    if (await this.isChecked()) {
      await this.callSelf(`function() {
        if (this.tagName === 'INPUT') {
          this.checked = false;
          this.dispatchEvent(new Event('input', { bubbles: true }));
          this.dispatchEvent(new Event('change', { bubbles: true }));
        }
      }`);
    }
  }

  async selectOption(
    values:
      | string
      | string[]
      | ElementHandle
      | ElementHandle[]
      | SelectOptionInput
      | SelectOptionInput[],
    _options?: TimeoutOption
  ): Promise<string[]> {
    this.requireHost('selectOption');
    const rawArr = Array.isArray(values) ? values : [values];
    const stringValues: string[] = [];
    const specs: Array<{ label?: string; value?: string; index?: number }> = [];
    for (const item of rawArr) {
      if (typeof item === 'string') {
        stringValues.push(item);
      } else if (isJSHandleLike(item)) {
        const val = await (item as ElementHandle).getAttribute('value');
        if (val !== null) stringValues.push(val);
      } else if (item && typeof item === 'object') {
        specs.push({ value: item.value, label: item.label, index: item.index });
      }
    }
    return this.callSelf<string[]>(ELEMENT_SELECT_OPTION_FN, [
      { kind: 'value', value: specs },
      { kind: 'value', value: stringValues },
    ]);
  }

  async setInputFiles(
    files: string | FilePayload | Array<string | FilePayload>,
    _options?: TimeoutOption
  ): Promise<void> {
    this.requireHost('setInputFiles');
    const list = Array.isArray(files) ? files : [files];
    const payloads: Array<{ name: string; mimeType: string; buffer: string }> = [];
    for (const item of list) {
      if (typeof item === 'string') {
        const resolved = path.resolve(item);
        const bytes = await fs.readFile(resolved);
        const name = path.basename(resolved);
        payloads.push({
          name,
          mimeType: guessMimeType(name),
          buffer: bytes.toString('base64'),
        });
      } else if (item && typeof item === 'object' && typeof item.name === 'string') {
        payloads.push({
          name: item.name,
          mimeType: item.mimeType || guessMimeType(item.name),
          buffer: Buffer.from(item.buffer).toString('base64'),
        });
      } else {
        throw new Error('elementHandle.setInputFiles expects file path(s) or FilePayload(s)');
      }
    }
    const errMsg = await this.callSelf<string | null>(ELEMENT_SET_INPUT_FILES_FN, [
      { kind: 'value', value: payloads },
    ]);
    if (errMsg) {
      throw new Error(`elementHandle.setInputFiles: ${errMsg}`);
    }
  }

  async screenshot(options?: ScreenshotOptions): Promise<Uint8Array> {
    const { host } = this.requireHost('screenshot');
    await this.scrollIntoViewIfNeeded();
    const box = await this.boundingBox();
    if (!box || box.width <= 0 || box.height <= 0) {
      throw new Error('elementHandle.screenshot: Element is not visible');
    }
    return host.page().screenshot({
      ...options,
      clip: box,
    });
  }

  async textContent(): Promise<string | null> {
    this.requireHost('textContent');
    return this.callSelf<string | null>('function() { return this.textContent; }');
  }

  async innerText(): Promise<string> {
    this.requireHost('innerText');
    return this.callSelf<string>('function() { return this.innerText ?? ""; }');
  }

  async innerHTML(): Promise<string> {
    this.requireHost('innerHTML');
    return this.callSelf<string>('function() { return this.innerHTML ?? ""; }');
  }

  async getAttribute(name: string): Promise<string | null> {
    this.requireHost('getAttribute');
    return this.callSelf<string | null>('function(n) { return this.getAttribute(n); }', [
      { kind: 'value', value: name },
    ]);
  }

  async inputValue(_options?: TimeoutOption): Promise<string> {
    this.requireHost('inputValue');
    return this.callSelf<string>(`function() {
      const tag = this.tagName;
      if (tag !== 'INPUT' && tag !== 'TEXTAREA' && tag !== 'SELECT') {
        throw new Error('Node is not an <input>, <textarea> or <select> element');
      }
      return String(this.value ?? '');
    }`);
  }

  async isVisible(): Promise<boolean> {
    this.requireHost('isVisible');
    return Boolean(await this.callSelf<boolean>(ELEMENT_VISIBILITY_FN));
  }

  async isHidden(): Promise<boolean> {
    return !(await this.isVisible());
  }

  async isEnabled(): Promise<boolean> {
    this.requireHost('isEnabled');
    return Boolean(await this.callSelf<boolean>(ELEMENT_ENABLED_FN));
  }

  async isDisabled(): Promise<boolean> {
    return !(await this.isEnabled());
  }

  async isChecked(): Promise<boolean> {
    this.requireHost('isChecked');
    return Boolean(await this.callSelf<boolean>(ELEMENT_CHECKED_FN));
  }

  async isEditable(): Promise<boolean> {
    this.requireHost('isEditable');
    return Boolean(await this.callSelf<boolean>(ELEMENT_EDITABLE_FN));
  }

  async waitForElementState(state: ElementState, options?: TimeoutOption): Promise<void> {
    const { host } = this.requireHost('waitForElementState');
    const timeout = options?.timeout ?? host.defaultTimeout();
    const deadline = timeout === 0 ? Infinity : Date.now() + timeout;
    let lastBox: { x: number; y: number; width: number; height: number } | null = null;
    while (true) {
      let satisfied = false;
      try {
        switch (state) {
          case 'visible':
            satisfied = await this.isVisible();
            break;
          case 'hidden':
            satisfied = await this.isHidden();
            break;
          case 'enabled':
            satisfied = await this.isEnabled();
            break;
          case 'disabled':
            satisfied = await this.isDisabled();
            break;
          case 'editable':
            satisfied = await this.isEditable();
            break;
          case 'stable': {
            const box = await this.boundingBox();
            if (
              box &&
              lastBox &&
              Math.abs(box.x - lastBox.x) < 0.5 &&
              Math.abs(box.y - lastBox.y) < 0.5 &&
              Math.abs(box.width - lastBox.width) < 0.5 &&
              Math.abs(box.height - lastBox.height) < 0.5
            ) {
              satisfied = true;
            }
            lastBox = box;
            break;
          }
          default:
            throw new Error(
              `elementHandle.waitForElementState: unknown state ${JSON.stringify(state)}`
            );
        }
      } catch (err) {
        if (isTestAbortedError(err)) throw err;
        if (state === 'hidden') return;
        throw err;
      }
      if (satisfied) return;
      if (Date.now() >= deadline) {
        throw new TimeoutError(
          `elementHandle.waitForElementState: Timeout ${timeout}ms exceeded waiting for element to be ${state}`
        );
      }
      await abortableDelay(Number.isFinite(deadline) ? Math.min(25, Math.max(1, deadline - Date.now())) : 25);
    }
  }

  async contentFrame(): Promise<Frame | null> {
    const { host } = this.requireHost('contentFrame');
    const info = await this.callSelf<{ name?: string; id?: string; src?: string } | null>(
      `function() {
        if (!this || !this.isConnected) return null;
        if (this.tagName !== 'IFRAME' && this.tagName !== 'FRAME') return null;
        let src = this.getAttribute('src') || '';
        try {
          if (this.contentWindow && this.contentWindow.location && this.contentWindow.location.href) {
            src = this.contentWindow.location.href;
          }
        } catch {}
        return { name: this.getAttribute('name') || '', id: this.id || '', src };
      }`
    );
    if (!info) return null;
    return host.resolveContentFrame(info);
  }

  async ownerFrame(): Promise<Frame | null> {
    const { host } = this.requireHost('ownerFrame');
    return host.resolveFrameById(this.frameId);
  }
}

export function createHandleFromDescriptor<T = unknown>(
  host: HandleHost,
  desc: RemoteHandleDescriptor | null | undefined
): RemoteJSHandleImpl<T> {
  if (!desc) {
    return new RemoteJSHandleImpl<T>({
      host,
      handleId: null,
      localValue: undefined as T,
      preview: 'JSHandle@undefined',
    });
  }
  if (desc.is_element && desc.handle_id) {
    return new ElementHandleImpl<T>({
      host,
      handleId: desc.handle_id,
      frameId: desc.frame_id ?? null,
      preview: desc.preview,
    });
  }
  return new RemoteJSHandleImpl<T>({
    host,
    handleId: desc.handle_id ?? null,
    frameId: desc.frame_id ?? null,
    localValue: desc.value as T,
    unserializableValue: desc.unserializable_value ?? null,
    preview: desc.preview,
  });
}

export function createLocalJSHandle<T = unknown>(
  fallbackPage: {
    evaluate<R, Arg = unknown>(fn: ((arg: Arg) => R | Promise<R>) | string, arg?: Arg): Promise<R>;
  },
  value: T,
  unserializable = false,
  preview?: string
): RemoteJSHandleImpl<T> {
  return new RemoteJSHandleImpl<T>({
    fallbackPage,
    handleId: null,
    localValue: value,
    localUnserializable: unserializable,
    preview,
  });
}

export async function evalWithHandlesOnHost<R, Arg = unknown>(
  host: HandleHost,
  fn: ((arg: Arg) => R | Promise<R>) | string,
  arg?: Arg,
  frameId?: string
): Promise<R> {
  await host.waitDialogReady();
  const fnSrc = buildFnSource(fn);
  const { wireArgs, needsHydration } = marshalSingleArg(arg);
  let expression: string;
  let args: HandleArgWire[];
  let wrapped = true;
  if (typeof fn === 'string' && arg === undefined) {
    if (canWrapAsExpression(fn)) {
      expression = `async () => { const __v = await (${fn}); return (${BROWSER_SERIALIZE_RESULT_EXPR})(__v); }`;
    } else {
      expression = fn;
      wrapped = false;
    }
    args = [];
  } else if (needsHydration) {
    expression = `async (__tree, ...__handles) => { ${HYDRATE_HELPER_SRC} const __v = await (${fnSrc})(__prHydrate(__tree, __handles)); return (${BROWSER_SERIALIZE_RESULT_EXPR})(__v); }`;
    args = wireArgs;
  } else if (wireArgs.length > 0) {
    expression = `async (__arg) => { const __v = await (${fnSrc})(__arg); return (${BROWSER_SERIALIZE_RESULT_EXPR})(__v); }`;
    args = wireArgs;
  } else {
    expression = `async () => { const __v = await (${fnSrc})(); return (${BROWSER_SERIALIZE_RESULT_EXPR})(__v); }`;
    args = [];
  }
  const resp = await host.client.send(host.sessionId, 'eval_handle', {
    expression,
    args,
    return_by_value: true,
    await_promise: true,
    frame_id: frameId || undefined,
    timeout_ms: host.defaultTimeout() || undefined,
  });
  if (!resp.page_url) await host.syncUrlBestEffort();
  const raw = unwrapReturnByValue<unknown>(resp.data?.payload);
  return (wrapped ? decodeEvaluateResult(raw) : raw) as R;
}

export async function evalHandleOnHost<R, Arg = unknown>(
  host: HandleHost,
  fn: ((arg: Arg) => R | Promise<R>) | string,
  arg?: Arg,
  frameId?: string
): Promise<JSHandle<Awaited<R>>> {
  await host.waitDialogReady();
  const fnSrc = buildFnSource(fn);
  const { wireArgs, needsHydration } = marshalSingleArg(arg);
  let expression: string;
  let args: HandleArgWire[];
  if (typeof fn === 'string' && arg === undefined) {
    expression = fn;
    args = [];
  } else if (needsHydration) {
    expression = `(__tree, ...__handles) => { ${HYDRATE_HELPER_SRC} return (${fnSrc})(__prHydrate(__tree, __handles)); }`;
    args = wireArgs;
  } else if (wireArgs.length > 0) {
    expression = fnSrc;
    args = wireArgs;
  } else {
    expression = `(${fnSrc})()`;
    args = [];
  }
  const resp = await host.client.send(host.sessionId, 'eval_handle', {
    expression,
    args,
    return_by_value: false,
    await_promise: true,
    frame_id: frameId || undefined,
    timeout_ms: host.defaultTimeout() || undefined,
  });
  return createHandleFromDescriptor<Awaited<R>>(
    host,
    resp.data?.payload as RemoteHandleDescriptor
  );
}

export async function queryHandleOnHost(
  host: HandleHost,
  selector: string,
  opts?: { parentHandleId?: string; frameId?: string; locator?: LocatorChainPayload; strict?: boolean }
): Promise<ElementHandle | null> {
  if (opts?.strict === true) {
    const handles = await queryHandlesOnHost(host, selector, opts);
    if (handles.length > 1) {
      await Promise.all(handles.map((h) => h.dispose().catch(() => {})));
      throw new Error(`strict mode violation: "${selector}" resolved to ${handles.length} elements`);
    }
    return handles[0] ?? null;
  }
  const effectiveLocator =
    opts?.locator ?? (!opts?.parentHandleId && selector ? { steps: selectorToSteps(selector) } : undefined);
  const resp = await host.client.send(host.sessionId, 'query_handle', {
    selector,
    parent_handle_id: opts?.parentHandleId,
    frame_id: opts?.frameId || undefined,
    locator: effectiveLocator,
  });
  const desc = resp.data?.payload as RemoteHandleDescriptor | null | undefined;
  if (!desc || !desc.handle_id || !desc.is_element) {
    return null;
  }
  return createHandleFromDescriptor(host, desc).asElement();
}

export async function queryHandlesOnHost(
  host: HandleHost,
  selector: string,
  opts?: { parentHandleId?: string; frameId?: string; locator?: LocatorChainPayload }
): Promise<ElementHandle[]> {
  const effectiveLocator =
    opts?.locator ?? (!opts?.parentHandleId && selector ? { steps: selectorToSteps(selector) } : undefined);
  const resp = await host.client.send(host.sessionId, 'query_handles', {
    selector,
    parent_handle_id: opts?.parentHandleId,
    frame_id: opts?.frameId || undefined,
    locator: effectiveLocator,
  });
  const list = (resp.data?.payload as RemoteHandleDescriptor[] | null | undefined) ?? [];
  const out: ElementHandle[] = [];
  for (const desc of list) {
    if (desc && desc.handle_id && desc.is_element) {
      const el = createHandleFromDescriptor(host, desc).asElement();
      if (el) out.push(el);
    }
  }
  return out;
}

export async function dollarEvalOnHost<R, Arg = unknown>(
  host: HandleHost,
  selector: string,
  pageFunction: ((element: any, arg: Arg) => R | Promise<R>) | string,
  arg?: Arg,
  opts?: { parentHandleId?: string; frameId?: string; strict?: boolean }
): Promise<R> {
  const strict = opts?.strict ?? host.strictSelectors?.() ?? false;
  const handle = await queryHandleOnHost(host, selector, { ...opts, strict });
  if (!handle) {
    throw new Error(`Failed to find element matching selector "${selector}"`);
  }
  try {
    return await handle.evaluate<R, Arg>(pageFunction, arg as Arg);
  } finally {
    await handle.dispose();
  }
}

export async function doubleDollarEvalOnHost<R, Arg = unknown>(
  host: HandleHost,
  selector: string,
  pageFunction: ((elements: any[], arg: Arg) => R | Promise<R>) | string,
  arg?: Arg,
  opts?: { parentHandleId?: string; frameId?: string }
): Promise<R> {
  const handles = await queryHandlesOnHost(host, selector, opts);
  try {
    const fnSrc = buildFnSource(pageFunction);
    const { wireArgs: extraArgs, needsHydration } = marshalSingleArg(arg);
    const elemArgs: HandleArgWire[] = handles.map((h) => ({
      kind: 'handle',
      handle_id: (h as ElementHandleImpl).handleId!,
    }));
    const count = elemArgs.length;
    let expression: string;
    let args: HandleArgWire[];
    if (needsHydration) {
      expression = `async (...__all) => { ${HYDRATE_HELPER_SRC} const __els = __all.slice(0, ${count}); const __tree = __all[${count}]; const __hs = __all.slice(${count + 1}); const __v = await (${fnSrc})(__els, __prHydrate(__tree, __hs)); return (${BROWSER_SERIALIZE_RESULT_EXPR})(__v); }`;
      args = [...elemArgs, ...extraArgs];
    } else if (extraArgs.length > 0) {
      expression = `async (...__all) => { const __els = __all.slice(0, ${count}); const __v = await (${fnSrc})(__els, __all[${count}]); return (${BROWSER_SERIALIZE_RESULT_EXPR})(__v); }`;
      args = [...elemArgs, ...extraArgs];
    } else if (elemArgs.length === 0) {
      expression = `async () => { const __v = await (${fnSrc})([]); return (${BROWSER_SERIALIZE_RESULT_EXPR})(__v); }`;
      args = [];
    } else {
      expression = `async (...__els) => { const __v = await (${fnSrc})(__els); return (${BROWSER_SERIALIZE_RESULT_EXPR})(__v); }`;
      args = elemArgs;
    }
    const resp = await host.client.send(host.sessionId, 'eval_handle', {
      expression,
      args,
      return_by_value: true,
      await_promise: true,
      frame_id: opts?.frameId || undefined,
      timeout_ms: host.defaultTimeout() || undefined,
    });
    return decodeEvaluateResult(unwrapReturnByValue<unknown>(resp.data?.payload)) as R;
  } finally {
    await Promise.all(handles.map((h) => h.dispose().catch(() => {})));
  }
}

export async function waitForSelectorOnHost(
  host: HandleHost,
  selector: string,
  options?: WaitForSelectorOptions,
  opts?: { parentHandleId?: string; frameId?: string }
): Promise<ElementHandle | null> {
  const state = options?.state ?? 'visible';
  if (state !== 'attached' && state !== 'detached' && state !== 'visible' && state !== 'hidden') {
    throw new Error(
      `waitForSelector: state must be one of "attached", "detached", "visible", "hidden"; got ${JSON.stringify(state)}`
    );
  }
  const strict = options?.strict ?? host.strictSelectors?.() ?? false;
  const rawTimeout = options?.timeout ?? host.defaultTimeout();
  const timeout = rawTimeout === 0 ? 300_000 : rawTimeout;
  const deadline = rawTimeout === 0 ? Infinity : Date.now() + timeout;

  while (true) {
    try {
      let handle: ElementHandle | null;
      if (strict) {
        const handles = await queryHandlesOnHost(host, selector, opts);
        if (handles.length > 1) {
          await Promise.all(handles.map((h) => h.dispose().catch(() => {})));
          throw new Error(`strict mode violation: "${selector}" resolved to ${handles.length} elements`);
        }
        handle = handles[0] ?? null;
      } else {
        handle = await queryHandleOnHost(host, selector, { ...opts, strict: false });
      }
      if (state === 'detached') {
        if (!handle) return null;
        await handle.dispose();
      } else if (state === 'hidden') {
        if (!handle) return null;
        const hidden = await handle.isHidden();
        await handle.dispose();
        if (hidden) return null;
      } else if (state === 'attached') {
        if (handle) return handle;
      } else {
        // state === 'visible'
        if (handle) {
          if (await handle.isVisible()) return handle;
          await handle.dispose();
        }
      }
    } catch (err) {
      if (
        isTestAbortedError(err) ||
        (err instanceof Error && err.message.startsWith('strict mode violation:'))
      ) {
        throw err;
      }
    }
    if (Date.now() >= deadline) {
      throw new TimeoutError(
        `waitForSelector: Timeout ${timeout}ms exceeded waiting for selector ${JSON.stringify(selector)} to be ${state}`
      );
    }
    await abortableDelay(Number.isFinite(deadline) ? Math.min(25, Math.max(1, deadline - Date.now())) : 25);
  }
}
