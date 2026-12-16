import type {
  AriaRole,
  ByRoleOptions,
  ClickOptions,
  ElementHandle,
  FilePayload,
  ForceTimeoutOptions,
  Frame,
  FrameLocator,
  HoverOptions,
  JSHandle,
  Locator,
  LocatorFilterOptions,
  Page,
  PressOptions,
  Response,
  SelectOptionInput,
  TimeoutOption,
  WaitForSelectorOptions,
} from './types.ts';
import { serializeEvaluateArg } from './serializeArg.ts';
import {
  containsJSHandle,
  dollarEvalOnHost,
  doubleDollarEvalOnHost,
  evalHandleOnHost,
  evalWithHandlesOnHost,
  queryHandleOnHost,
  queryHandlesOnHost,
  waitForSelectorOnHost,
  type HandleHost,
} from './handles.ts';
import { instrumentApi } from './apiCall.ts';

export interface DaemonFrameSnapshot {
  frame_id: string;
  parent_frame_id?: string | null;
  name: string;
  url: string;
  is_main: boolean;
  detached?: boolean;
}

export interface FrameLifecycleEvent {
  type: 'frame_attached' | 'frame_navigated' | 'frame_detached';
  frame_id: string;
  parent_frame_id?: string | null;
  name?: string;
  url?: string;
}

/** What a frame tree needs from its page. */
export interface FrameHost {
  page(): Page;
  listFrames(): Promise<DaemonFrameSnapshot[]>;
  evalInFrame(
    frameId: string,
    expression: string,
    awaitPromise: boolean,
    timeoutMs?: number
  ): Promise<unknown>;
  navigateFrame(
    frameId: string,
    url: string,
    waitUntil?: string,
    timeoutMs?: number
  ): Promise<{ url: string }>;
  waitForFrameLoadState(frameId: string, state: string, timeoutMs?: number): Promise<void>;
  /** The page's URL matching (globs as in `page.route`). */
  matchesUrl(url: string, matcher: string | RegExp | ((url: URL) => boolean)): boolean;
  defaultTimeout(): number;
  handleHost(): HandleHost;
}

const FRAME_OWNERS = 'iframe, frame';

const FRAME_CONTENT_JS = `(() => {
  const dt = document.doctype;
  const prefix = dt ? new XMLSerializer().serializeToString(dt) + '\\n' : '';
  return prefix + (document.documentElement ? document.documentElement.outerHTML : '');
})()`;

/**
 * Normalizes method-shorthand functions (`foo(x) { ... }`) to valid function expressions
 * (`function foo(x) { ... }`) so `(${src})(arg)` parses cleanly.
 */
function normalizeFnSource(src: string): string {
  const trimmed = src.trim();
  if (
    trimmed.startsWith('function') ||
    trimmed.startsWith('async function') ||
    trimmed.startsWith('(') ||
    trimmed.startsWith('async (') ||
    /^(?:async\s+)?[A-Za-z_$][\w$]*\s*=>/.test(trimmed)
  ) {
    return trimmed;
  }
  if (trimmed.startsWith('async ')) {
    return `async function ${trimmed.slice(6)}`;
  }
  return `function ${trimmed}`;
}

/** What `route`, `unroute` and `frame({ url })` match a URL against, as in Playwright. */
export type UrlMatcher = string | RegExp | ((url: URL) => boolean);

export class FrameImpl implements Frame {
  frameId: string;
  private snapshot: { url: string; name: string };
  detached = false;
  childList: FrameImpl[] = [];
  parent: FrameImpl | null;
  readonly isMain: boolean;

  private readonly tree: FrameTree;

  constructor(
    tree: FrameTree,
    frameId: string,
    parent: FrameImpl | null,
    isMain: boolean,
    snapshot: { url: string; name: string }
  ) {
    this.tree = tree;
    this.frameId = frameId;
    this.parent = parent;
    this.isMain = isMain;
    this.snapshot = snapshot;
  }

  update(snapshot: { url?: string; name?: string }): void {
    if (snapshot.url !== undefined && (snapshot.url !== '' || this.snapshot.url === '')) {
      this.snapshot.url = snapshot.url;
    }
    if (snapshot.name !== undefined && (snapshot.name !== '' || this.snapshot.name === '')) {
      this.snapshot.name = snapshot.name;
    }
  }

  page(): Page {
    return this.tree.host.page();
  }

  url(): string {
    return this.snapshot.url;
  }

  name(): string {
    return this.snapshot.name;
  }

  parentFrame(): Frame | null {
    return this.parent;
  }

  childFrames(): Frame[] {
    return [...this.childList];
  }

  isDetached(): boolean {
    return this.detached;
  }

  private assertAttached(action: string): void {
    if (this.detached) {
      throw new Error(`frame.${action}: Frame was detached`);
    }
  }

  async title(): Promise<string> {
    this.assertAttached('title');
    if (this.isMain) return this.page().title();
    const res = await this.evaluate<string>('document.title');
    return typeof res === 'string' ? res : '';
  }

  async content(): Promise<string> {
    this.assertAttached('content');
    if (this.isMain && !this.frameId) return this.page().content();
    const res = await this.evaluate<string>(FRAME_CONTENT_JS);
    return typeof res === 'string' ? res : '';
  }

  async evaluate<R, Arg = unknown>(
    pageFunction: ((arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R> {
    this.assertAttached('evaluate');
    if (arg !== undefined && containsJSHandle(arg)) {
      return await evalWithHandlesOnHost<R, Arg>(
        this.tree.host.handleHost(),
        pageFunction,
        arg,
        this.isMain ? undefined : this.frameId
      );
    }
    if (this.isMain && !this.frameId) {
      return await this.page().evaluate<R, Arg>(pageFunction, arg as Arg);
    }
    const rawExpr =
      typeof pageFunction === 'function'
        ? `(${normalizeFnSource(pageFunction.toString())})(${arg !== undefined ? serializeEvaluateArg(arg) : ''})`
        : arg !== undefined
          ? `(${pageFunction})(${serializeEvaluateArg(arg)})`
          : pageFunction;
    const wrapBox =
      typeof pageFunction === 'function' || arg !== undefined || !/[;{}]/.test(rawExpr);
    const expression = wrapBox
      ? `(async () => { const __v = await (${rawExpr}); return __v === undefined ? { __pr_undef: true } : { __pr_val: __v }; })()`
      : rawExpr;
    const rawPayload = await this.tree.host.evalInFrame(
      this.frameId,
      expression,
      true,
      this.tree.host.defaultTimeout()
    );
    if (wrapBox && rawPayload && typeof rawPayload === 'object') {
      if ('__pr_undef' in (rawPayload as Record<string, unknown>)) {
        return undefined as R;
      }
      if ('__pr_val' in (rawPayload as Record<string, unknown>)) {
        return (rawPayload as { __pr_val: R }).__pr_val;
      }
    }
    return rawPayload as R;
  }

  async evaluateHandle<R, Arg = unknown>(
    pageFunction: ((arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<JSHandle<Awaited<R>>> {
    this.assertAttached('evaluateHandle');
    return evalHandleOnHost<R, Arg>(
      this.tree.host.handleHost(),
      pageFunction,
      arg,
      this.isMain ? undefined : this.frameId
    );
  }

  async $(selector: string): Promise<ElementHandle | null> {
    this.assertAttached('$');
    return queryHandleOnHost(this.tree.host.handleHost(), selector, {
      frameId: this.isMain ? undefined : this.frameId,
    });
  }

  async $$(selector: string): Promise<ElementHandle[]> {
    this.assertAttached('$$');
    return queryHandlesOnHost(this.tree.host.handleHost(), selector, {
      frameId: this.isMain ? undefined : this.frameId,
    });
  }

  async $eval<R, Arg = unknown>(
    selector: string,
    pageFunction: ((element: any, arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R> {
    this.assertAttached('$eval');
    return dollarEvalOnHost<R, Arg>(this.tree.host.handleHost(), selector, pageFunction, arg, {
      frameId: this.isMain ? undefined : this.frameId,
    });
  }

  async $$eval<R, Arg = unknown>(
    selector: string,
    pageFunction: ((elements: any[], arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R> {
    this.assertAttached('$$eval');
    return doubleDollarEvalOnHost<R, Arg>(
      this.tree.host.handleHost(),
      selector,
      pageFunction,
      arg,
      {
        frameId: this.isMain ? undefined : this.frameId,
      }
    );
  }

  async waitForSelector(
    selector: string,
    options?: WaitForSelectorOptions
  ): Promise<ElementHandle | null> {
    this.assertAttached('waitForSelector');
    return waitForSelectorOnHost(this.tree.host.handleHost(), selector, options, {
      frameId: this.isMain ? undefined : this.frameId,
    });
  }

  async goto(
    url: string,
    options?: {
      timeout?: number;
      waitUntil?: 'load' | 'domcontentloaded' | 'networkidle' | 'commit';
      referer?: string;
    }
  ): Promise<Response | null> {
    this.assertAttached('goto');
    if (this.isMain) {
      return await this.page().goto(url, options);
    }
    const timeout = options?.timeout ?? this.tree.host.defaultTimeout();
    const res = await this.tree.host.navigateFrame(this.frameId, url, options?.waitUntil, timeout);
    if (res && typeof res.url === 'string' && res.url) {
      this.snapshot.url = res.url;
    } else {
      this.snapshot.url = url;
    }
    void this.tree.refresh().catch(() => {});
    return null;
  }

  async waitForLoadState(
    state: 'load' | 'domcontentloaded' | 'networkidle' = 'load',
    options?: TimeoutOption
  ): Promise<void> {
    this.assertAttached('waitForLoadState');
    if (this.isMain && !this.frameId) {
      await this.page().waitForLoadState(state, options);
      return;
    }
    const timeout = options?.timeout ?? this.tree.host.defaultTimeout();
    await this.tree.host.waitForFrameLoadState(this.frameId, state, timeout);
  }

  private scope(): Page | FrameLocator {
    if (this.isMain || !this.parent) {
      return this.page();
    }
    const parentScope = this.parent.scope();
    if (this.snapshot.name) {
      const escaped = this.snapshot.name.replace(/\\/g, '\\\\').replace(/"/g, '\\"');
      return parentScope
        .frameLocator(`iframe[name="${escaped}"], frame[name="${escaped}"], iframe[id="${escaped}"], frame[id="${escaped}"]`)
        .first();
    }
    const idx = Math.max(0, this.parent.childList.indexOf(this));
    return parentScope.frameLocator(FRAME_OWNERS).nth(idx);
  }

  locator(selector: string, options?: LocatorFilterOptions): Locator {
    return this.scope().locator(selector, options);
  }

  frameLocator(selector: string): FrameLocator {
    return this.scope().frameLocator(selector);
  }

  getByRole(role: AriaRole, options?: ByRoleOptions): Locator {
    return this.scope().getByRole(role, options);
  }

  getByText(text: string | RegExp, options?: { exact?: boolean }): Locator {
    return this.scope().getByText(text, options);
  }

  getByLabel(text: string | RegExp, options?: { exact?: boolean }): Locator {
    return this.scope().getByLabel(text, options);
  }

  getByPlaceholder(text: string | RegExp, options?: { exact?: boolean }): Locator {
    return this.scope().getByPlaceholder(text, options);
  }

  getByAltText(text: string | RegExp, options?: { exact?: boolean }): Locator {
    return this.scope().getByAltText(text, options);
  }

  getByTitle(text: string | RegExp, options?: { exact?: boolean }): Locator {
    return this.scope().getByTitle(text, options);
  }

  getByTestId(testId: string | RegExp): Locator {
    return this.scope().getByTestId(testId);
  }

  private targetLocator(selector: string, options?: { strict?: boolean }): Locator {
    const loc = this.locator(selector);
    return options?.strict ? loc : loc.first();
  }

  async click(selector: string, options?: ClickOptions & { strict?: boolean }): Promise<void> {
    await this.targetLocator(selector, options).click(options);
  }

  async dblclick(selector: string, options?: ClickOptions & { strict?: boolean }): Promise<void> {
    await this.targetLocator(selector, options).dblclick(options);
  }

  async fill(selector: string, value: string, options?: ForceTimeoutOptions & { strict?: boolean }): Promise<void> {
    await this.targetLocator(selector, options).fill(value, options);
  }

  async focus(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<void> {
    await this.targetLocator(selector, options).focus(options);
  }

  async hover(selector: string, options?: HoverOptions & { strict?: boolean }): Promise<void> {
    await this.targetLocator(selector, options).hover(options);
  }

  async press(selector: string, key: string, options?: PressOptions & { strict?: boolean }): Promise<void> {
    await this.targetLocator(selector, options).press(key, options);
  }

  async check(selector: string, options?: ForceTimeoutOptions & { strict?: boolean }): Promise<void> {
    await this.targetLocator(selector, options).check(options);
  }

  async uncheck(selector: string, options?: ForceTimeoutOptions & { strict?: boolean }): Promise<void> {
    await this.targetLocator(selector, options).uncheck(options);
  }

  async selectOption(
    selector: string,
    values: string | string[] | SelectOptionInput | SelectOptionInput[] | null,
    options?: TimeoutOption & { strict?: boolean }
  ): Promise<string[]> {
    return this.targetLocator(selector, options).selectOption(values === null ? [] : values, options);
  }

  async setInputFiles(
    selector: string,
    files: string | string[] | FilePayload | FilePayload[],
    options?: TimeoutOption & { strict?: boolean }
  ): Promise<void> {
    await this.targetLocator(selector, options).setInputFiles(files, options);
  }

  async textContent(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<string | null> {
    return this.targetLocator(selector, options).textContent(options);
  }

  async innerText(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<string> {
    return this.targetLocator(selector, options).innerText(options);
  }

  async innerHTML(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<string> {
    return this.targetLocator(selector, options).innerHTML(options);
  }

  async getAttribute(selector: string, name: string, options?: TimeoutOption & { strict?: boolean }): Promise<string | null> {
    return this.targetLocator(selector, options).getAttribute(name, options);
  }

  async inputValue(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<string> {
    return this.targetLocator(selector, options).inputValue(options);
  }

  async isVisible(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean> {
    return this.targetLocator(selector, options).isVisible(options);
  }

  async isHidden(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean> {
    return this.targetLocator(selector, options).isHidden(options);
  }

  async isEnabled(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean> {
    return this.targetLocator(selector, options).isEnabled(options);
  }

  async isDisabled(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean> {
    return this.targetLocator(selector, options).isDisabled(options);
  }

  async isChecked(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean> {
    return this.targetLocator(selector, options).isChecked(options);
  }

  async isEditable(selector: string, options?: TimeoutOption & { strict?: boolean }): Promise<boolean> {
    return this.targetLocator(selector, options).isEditable(options);
  }
}

/**
 * The page's live frame tree, backed by daemon frame snapshots (`list_frames`) and live
 * lifecycle events (`frame_attached`, `frame_navigated`, `frame_detached`).
 * Preserves stable `Frame` object identity per daemon `frame_id`.
 */
export class FrameTree {
  readonly main: FrameImpl;
  private byId = new Map<string, FrameImpl>();
  private pending: Promise<void> | null = null;

  readonly host: FrameHost;

  constructor(host: FrameHost) {
    this.host = host;
    this.main = new FrameImpl(this, '', null, true, { url: '', name: '' });
  }

  /** Frames from the live tree, main frame first; triggers a background refresh. */
  frames(): Frame[] {
    void this.refresh().catch(() => {});
    const all: FrameImpl[] = [];
    const seen = new Set<FrameImpl>();
    const visit = (f: FrameImpl) => {
      if (seen.has(f)) return;
      seen.add(f);
      all.push(f);
      f.childList.forEach(visit);
    };
    visit(this.main);
    return all;
  }

  frame(selector: string | { name?: string; url?: UrlMatcher }): Frame | null {
    const wanted = typeof selector === 'string' ? { name: selector } : selector;
    for (const f of this.frames()) {
      if (wanted.name !== undefined && f.name() !== wanted.name) continue;
      if (wanted.url !== undefined && !this.host.matchesUrl(f.url(), wanted.url)) continue;
      return f;
    }
    return null;
  }

  refresh(): Promise<void> {
    this.pending ??= (async () => {
      try {
        const snap = await this.host.listFrames();
        if (Array.isArray(snap) && snap.length > 0) {
          this.applySnapshot(snap);
        }
      } finally {
        this.pending = null;
      }
    })();
    return this.pending;
  }

  /**
   * Applies one live daemon frame lifecycle event and returns the Playwright event to emit
   * (or `null` if suppressed, e.g. duplicate attach or unknown detach).
   */
  applyEvent(
    ev: FrameLifecycleEvent
  ): { event: 'frameattached' | 'framenavigated' | 'framedetached'; frame: FrameImpl } | null {
    const id = ev.frame_id;
    if (!id) return null;

    if (ev.type === 'frame_attached') {
      const existing = this.byId.get(id);
      if (existing) {
        existing.update({ name: ev.name, url: ev.url });
        return null;
      }
      const parent =
        ev.parent_frame_id && this.byId.has(ev.parent_frame_id)
          ? this.byId.get(ev.parent_frame_id)!
          : this.main;
      const frame = new FrameImpl(this, id, parent, false, {
        url: ev.url ?? '',
        name: ev.name ?? '',
      });
      this.byId.set(id, frame);
      if (!parent.childList.includes(frame)) {
        parent.childList.push(frame);
      }
      return { event: 'frameattached', frame };
    }

    if (ev.type === 'frame_navigated') {
      const isMain =
        !ev.parent_frame_id && (this.main.frameId === '' || this.main.frameId === id);
      if (isMain) {
        this.main.frameId = id;
        this.byId.set(id, this.main);
        this.main.update({ url: ev.url ?? '', name: ev.name ?? '' });
        return { event: 'framenavigated', frame: this.main };
      }
      let frame = this.byId.get(id);
      if (!frame) {
        const parent =
          ev.parent_frame_id && this.byId.has(ev.parent_frame_id)
            ? this.byId.get(ev.parent_frame_id)!
            : this.main;
        frame = new FrameImpl(this, id, parent, false, {
          url: ev.url ?? '',
          name: ev.name ?? '',
        });
        this.byId.set(id, frame);
        if (!parent.childList.includes(frame)) {
          parent.childList.push(frame);
        }
      } else {
        frame.update({ url: ev.url, name: ev.name });
      }
      return { event: 'framenavigated', frame };
    }

    if (ev.type === 'frame_detached') {
      const frame = this.byId.get(id);
      if (!frame || frame === this.main) return null;
      const detachSubtree = (node: FrameImpl) => {
        node.detached = true;
        this.byId.delete(node.frameId);
        const kids = node.childList;
        node.childList = [];
        for (const child of kids) {
          detachSubtree(child);
        }
      };
      detachSubtree(frame);
      if (frame.parent) {
        frame.parent.childList = frame.parent.childList.filter((c) => c !== frame);
      }
      return { event: 'framedetached', frame };
    }

    return null;
  }

  /** Reconciles the live tree with a daemon `list_frames` snapshot while preserving Frame identity. */
  applySnapshot(snap: DaemonFrameSnapshot[]): void {
    const seen = new Set<string>();
    const mainSnap = snap.find((f) => f.is_main) ?? snap[0];
    if (mainSnap) {
      if (this.main.frameId && this.main.frameId !== mainSnap.frame_id) {
        this.byId.delete(this.main.frameId);
      }
      this.main.frameId = mainSnap.frame_id;
      this.main.update({ url: mainSnap.url, name: mainSnap.name });
      this.byId.set(mainSnap.frame_id, this.main);
      seen.add(mainSnap.frame_id);
    }

    // First pass: ensure every non-main frame exists in `byId`.
    for (const item of snap) {
      if (item.frame_id === this.main.frameId) continue;
      seen.add(item.frame_id);
      let frame = this.byId.get(item.frame_id);
      if (!frame) {
        frame = new FrameImpl(this, item.frame_id, this.main, false, {
          url: item.url,
          name: item.name,
        });
        this.byId.set(item.frame_id, frame);
      } else {
        frame.detached = false;
        frame.update({ url: item.url, name: item.name });
      }
    }

    // Mark missing frames as detached.
    for (const [id, frame] of [...this.byId.entries()]) {
      if (frame === this.main) continue;
      if (!seen.has(id)) {
        frame.detached = true;
        this.byId.delete(id);
      }
    }

    // Second pass: rebuild parent -> childList links in snapshot order.
    for (const frame of this.byId.values()) {
      frame.childList = [];
    }
    for (const item of snap) {
      if (item.frame_id === this.main.frameId) continue;
      const frame = this.byId.get(item.frame_id);
      if (!frame) continue;
      const parent =
        item.parent_frame_id && this.byId.has(item.parent_frame_id)
          ? this.byId.get(item.parent_frame_id)!
          : this.main;
      frame.parent = parent;
      parent.childList.push(frame);
    }
  }
}

// A test timeout names the call it interrupted (`frame.waitForLoadState`…).
instrumentApi(FrameImpl.prototype, 'frame');
