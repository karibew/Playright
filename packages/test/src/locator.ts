import fs from 'node:fs/promises';
import path from 'node:path';
import { PlayRightRpcError, type DaemonSocketClient } from './ipc.ts';
import type {
  AriaRole,
  ByRoleOptions,
  ClickOptions,
  ForceTimeoutOptions,
  FrameLocator,
  Locator,
  LocatorChainPayload,
  LocatorFilterOptions,
  LocatorStepPayload,
  ScreenshotOptions,
  StringMatcherPayload,
  TimeoutOption,
} from './types.ts';

export function toStringMatcher(
  input: string | RegExp,
  exact: boolean
): StringMatcherPayload {
  if (input instanceof RegExp) {
    return {
      match_kind: 'regex',
      source: input.source,
      flags: input.flags.replace(/g/g, ''),
    };
  }
  return exact
    ? { match_kind: 'exact', value: input }
    : { match_kind: 'substring', value: input };
}

export const LOCATOR_BRAND = Symbol.for('playright.LocatorImpl');

export function isLocatorLike(val: unknown): val is LocatorImpl {
  return (
    val instanceof LocatorImpl ||
    (typeof val === 'object' &&
      val !== null &&
      (val as Record<symbol, unknown>)[LOCATOR_BRAND] === true)
  );
}

export class LocatorImpl implements Locator {
  readonly [LOCATOR_BRAND] = true;
  readonly chain: LocatorChainPayload;
  readonly client: DaemonSocketClient;
  readonly sessionId: string;
  readonly defaultTimeout: number;
  readonly settleMode: string;
  readonly beforeAction?: () => Promise<void>;
  readonly onUrlUpdate?: (url: string) => void;

  constructor(
    client: DaemonSocketClient,
    sessionId: string,
    steps: LocatorStepPayload[],
    defaultTimeout = 5000,
    settleMode = 'smart',
    beforeAction?: () => Promise<void>,
    onUrlUpdate?: (url: string) => void
  ) {
    this.client = client;
    this.sessionId = sessionId;
    this.chain = { steps };
    this.defaultTimeout = defaultTimeout;
    this.settleMode = settleMode;
    this.beforeAction = beforeAction;
    this.onUrlUpdate = onUrlUpdate;
  }

  private append(step: LocatorStepPayload): LocatorImpl {
    return new LocatorImpl(
      this.client,
      this.sessionId,
      [...this.chain.steps, step],
      this.defaultTimeout,
      this.settleMode,
      this.beforeAction,
      this.onUrlUpdate
    );
  }

  locator(selector: string, options?: LocatorFilterOptions): Locator {
    let next: LocatorImpl = selector.startsWith('xpath=') || selector.startsWith('//')
      ? this.append({
          kind: 'x_path',
          expression: selector.startsWith('xpath=') ? selector.slice(6) : selector,
        })
      : this.append({ kind: 'css', selector });
    if (options) {
      next = next.filter(options) as LocatorImpl;
    }
    return next;
  }

  getByRole(role: AriaRole, options?: ByRoleOptions): Locator {
    return this.append({
      kind: 'role',
      role,
      name:
        options?.name !== undefined
          ? toStringMatcher(options.name, !!options?.exact)
          : undefined,
      exact: options?.exact,
      checked: options?.checked,
      disabled: options?.disabled,
      level: options?.level,
      pressed: options?.pressed,
      expanded: options?.expanded,
      selected: options?.selected,
      include_hidden: options?.includeHidden || undefined,
    });
  }

  getByText(text: string | RegExp, options?: { exact?: boolean }): Locator {
    const exact = !!options?.exact;
    return this.append({
      kind: 'text',
      matcher: toStringMatcher(text, exact),
      exact,
    });
  }

  getByLabel(text: string | RegExp, options?: { exact?: boolean }): Locator {
    const exact = !!options?.exact;
    return this.append({
      kind: 'label',
      matcher: toStringMatcher(text, exact),
      exact,
    });
  }

  getByPlaceholder(text: string | RegExp, options?: { exact?: boolean }): Locator {
    const exact = !!options?.exact;
    return this.append({
      kind: 'placeholder',
      matcher: toStringMatcher(text, exact),
      exact,
    });
  }

  getByAltText(text: string | RegExp, options?: { exact?: boolean }): Locator {
    const exact = !!options?.exact;
    return this.append({
      kind: 'alt_text',
      matcher: toStringMatcher(text, exact),
      exact,
    });
  }

  getByTitle(text: string | RegExp, options?: { exact?: boolean }): Locator {
    const exact = !!options?.exact;
    return this.append({
      kind: 'title',
      matcher: toStringMatcher(text, exact),
      exact,
    });
  }

  getByTestId(testId: string | RegExp): Locator {
    return this.append({
      kind: 'test_id',
      matcher: toStringMatcher(testId, true),
    });
  }

  private relativeChainIfSharedFrame(sub: LocatorImpl): LocatorChainPayload {
    let lastEnterIdx = -1;
    for (let i = 0; i < this.chain.steps.length; i++) {
      if (this.chain.steps[i].kind === 'enter_frame') {
        lastEnterIdx = i;
      }
    }
    if (lastEnterIdx >= 0 && sub.chain.steps.length > lastEnterIdx + 1) {
      const parentPrefix = JSON.stringify(this.chain.steps.slice(0, lastEnterIdx + 1));
      const subPrefix = JSON.stringify(sub.chain.steps.slice(0, lastEnterIdx + 1));
      if (parentPrefix === subPrefix) {
        return { steps: sub.chain.steps.slice(lastEnterIdx + 1) };
      }
    }
    return sub.chain;
  }

  filter(options: LocatorFilterOptions): Locator {
    return this.append({
      kind: 'filter',
      has_text:
        options.hasText !== undefined
          ? toStringMatcher(options.hasText, false)
          : undefined,
      has_not_text:
        options.hasNotText !== undefined
          ? toStringMatcher(options.hasNotText, false)
          : undefined,
      has: isLocatorLike(options.has)
        ? this.relativeChainIfSharedFrame(options.has)
        : undefined,
      has_not: isLocatorLike(options.hasNot)
        ? this.relativeChainIfSharedFrame(options.hasNot)
        : undefined,
    });
  }

  and(other: Locator): Locator {
    if (!isLocatorLike(other)) {
      throw new Error('and() requires a PlayRight Locator');
    }
    return this.append({ kind: 'and', other: other.chain });
  }

  or(other: Locator): Locator {
    if (!isLocatorLike(other)) {
      throw new Error('or() requires a PlayRight Locator');
    }
    return this.append({ kind: 'or', other: other.chain });
  }

  first(): Locator {
    return this.append({ kind: 'nth', index: 0 });
  }

  last(): Locator {
    return this.append({ kind: 'nth', index: -1 });
  }

  nth(index: number): Locator {
    return this.append({ kind: 'nth', index });
  }

  /** Tells the active test which locator failed, so reporters can name it. */
  private noteFailure(err: unknown): never {
    const ctx = (globalThis as Record<string, unknown>).__playrightExpectContext as
      | { lastFailedLocator?: string; lastNearMatches?: unknown }
      | null
      | undefined;
    if (ctx && err instanceof PlayRightRpcError) {
      ctx.lastFailedLocator = this.describe();
      if (err.nearMatches) ctx.lastNearMatches = err.nearMatches;
    }
    throw err;
  }

  private async runAction(action: unknown, timeout?: number): Promise<unknown> {
    if (this.beforeAction) {
      await this.beforeAction();
    }
    const resp = await this.client
      .send(this.sessionId, 'locator_action', {
        locator: this.chain,
        action,
        timeout_ms: timeout ?? this.defaultTimeout,
        settle_mode: this.settleMode,
      })
      .catch((err) => this.noteFailure(err));
    const payload = resp.data?.payload as { message?: string } | undefined;
    if (
      payload &&
      typeof payload.message === 'string' &&
      /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(payload.message)
    ) {
      this.onUrlUpdate?.(payload.message);
    }
    return resp.data?.payload;
  }

  private async runQuery<T>(query: unknown, timeout?: number): Promise<T> {
    const resp = await this.client
      .send(this.sessionId, 'locator_query', {
        locator: this.chain,
        query,
        timeout_ms: timeout ?? this.defaultTimeout,
      })
      .catch((err) => this.noteFailure(err));
    return resp.data?.payload as T;
  }

  private async runEvaluate<R>(
    kind: 'evaluate' | 'evaluate_all',
    fn: ((...args: any[]) => unknown) | string,
    arg: unknown,
    timeout?: number
  ): Promise<R> {
    const boxed = await this.runQuery<
      { __pr_val?: R; __pr_undef?: 1; __pr_eval_error?: string } | null
    >(
      {
        query: kind,
        expression: typeof fn === 'function' ? fn.toString() : fn,
        arg: arg === undefined ? null : arg,
      },
      timeout
    );
    if (boxed && typeof boxed === 'object') {
      if (typeof boxed.__pr_eval_error === 'string') {
        throw new Error(`${this.describe()}.${kind === 'evaluate' ? 'evaluate' : 'evaluateAll'}: ${boxed.__pr_eval_error}`);
      }
      if ('__pr_val' in boxed) return boxed.__pr_val as R;
    }
    return undefined as R;
  }

  async evaluate<R, Arg = unknown>(
    fn: ((element: any, arg: Arg) => R | Promise<R>) | string,
    arg?: Arg,
    options?: TimeoutOption
  ): Promise<R> {
    return this.runEvaluate<R>('evaluate', fn, arg, options?.timeout);
  }

  async evaluateAll<R, Arg = unknown>(
    fn: ((elements: any[], arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R> {
    return this.runEvaluate<R>('evaluate_all', fn, arg, 0);
  }

  async click(options?: ClickOptions): Promise<void> {
    await this.runAction(
      {
        action: 'click',
        button: options?.button ?? 'left',
        click_count: options?.clickCount ?? 1,
        force: !!options?.force,
      },
      options?.timeout
    );
  }

  async dblclick(options?: ClickOptions): Promise<void> {
    await this.runAction(
      {
        action: 'click',
        button: options?.button ?? 'left',
        click_count: 2,
        force: !!options?.force,
      },
      options?.timeout
    );
  }

  async fill(value: string, options?: TimeoutOption): Promise<void> {
    await this.runAction({ action: 'fill', value }, options?.timeout);
  }

  async clear(options?: TimeoutOption): Promise<void> {
    await this.runAction({ action: 'clear' }, options?.timeout);
  }

  async press(key: string, options?: TimeoutOption): Promise<void> {
    await this.runAction({ action: 'press', key }, options?.timeout);
  }

  async pressSequentially(
    text: string,
    options?: { delay?: number; timeout?: number }
  ): Promise<void> {
    await this.runAction(
      { action: 'press_sequentially', text, delay_ms: options?.delay ?? 0 },
      options?.timeout
    );
  }

  async selectOption(
    values:
      | string
      | string[]
      | { label?: string; value?: string; index?: number }
      | Array<{ label?: string; value?: string; index?: number }>,
    options?: TimeoutOption
  ): Promise<string[]> {
    const rawArr = Array.isArray(values) ? values : [values];
    const stringValues: string[] = [];
    const specs: Array<{ label?: string; value?: string; index?: number }> = [];
    for (const item of rawArr) {
      if (typeof item === 'string') {
        stringValues.push(item);
      } else if (item && typeof item === 'object') {
        specs.push({
          value: item.value,
          label: item.label,
          index: item.index,
        });
      }
    }
    const payload = await this.runAction(
      { action: 'select_option', values: stringValues, specs },
      options?.timeout
    );
    if (Array.isArray(payload)) {
      return payload.map((x) => String(x));
    }
    return stringValues;
  }

  async check(options?: ForceTimeoutOptions): Promise<void> {
    await this.runAction(
      { action: 'check', force: !!options?.force },
      options?.timeout
    );
  }

  async uncheck(options?: ForceTimeoutOptions): Promise<void> {
    await this.runAction(
      { action: 'uncheck', force: !!options?.force },
      options?.timeout
    );
  }

  async hover(options?: ForceTimeoutOptions): Promise<void> {
    await this.runAction(
      { action: 'hover', force: !!options?.force },
      options?.timeout
    );
  }

  async focus(options?: TimeoutOption): Promise<void> {
    await this.runAction({ action: 'focus' }, options?.timeout);
  }

  async scrollIntoViewIfNeeded(options?: TimeoutOption): Promise<void> {
    await this.runAction({ action: 'scroll_into_view' }, options?.timeout);
  }

  async setInputFiles(
    files: string | string[],
    options?: TimeoutOption
  ): Promise<void> {
    const arr = (Array.isArray(files) ? files : [files]).map((f) => {
      if (typeof f !== 'string' || !f.trim()) {
        throw new Error('setInputFiles requires non-empty file path string(s)');
      }
      return path.resolve(f);
    });
    await this.runAction(
      { action: 'set_input_files', files: arr },
      options?.timeout
    );
  }

  async textContent(options?: TimeoutOption): Promise<string | null> {
    return this.runQuery<string | null>({ query: 'text_content' }, options?.timeout);
  }

  async ariaSnapshot(options?: TimeoutOption): Promise<string> {
    return this.runQuery<string>({ query: 'aria_snapshot' }, options?.timeout);
  }

  async innerText(options?: TimeoutOption): Promise<string> {
    return this.runQuery<string>({ query: 'inner_text' }, options?.timeout);
  }

  async inputValue(options?: TimeoutOption): Promise<string> {
    return this.runQuery<string>({ query: 'input_value' }, options?.timeout);
  }

  async getAttribute(name: string, options?: TimeoutOption): Promise<string | null> {
    return this.runQuery<string | null>(
      { query: 'get_attribute', name },
      options?.timeout
    );
  }

  async isVisible(options?: TimeoutOption): Promise<boolean> {
    return this.runQuery<boolean>({ query: 'is_visible' }, options?.timeout);
  }

  async isEnabled(options?: TimeoutOption): Promise<boolean> {
    return this.runQuery<boolean>({ query: 'is_enabled' }, options?.timeout);
  }

  async isChecked(options?: TimeoutOption): Promise<boolean> {
    return this.runQuery<boolean>({ query: 'is_checked' }, options?.timeout);
  }

  async count(): Promise<number> {
    return this.runQuery<number>({ query: 'count' });
  }

  async all(): Promise<Locator[]> {
    const total = await this.count();
    const out: Locator[] = [];
    for (let i = 0; i < total; i++) {
      out.push(this.nth(i));
    }
    return out;
  }

  async boundingBox(
    options?: TimeoutOption
  ): Promise<{ x: number; y: number; width: number; height: number } | null> {
    return this.runQuery<{ x: number; y: number; width: number; height: number } | null>(
      { query: 'bounding_box' },
      options?.timeout
    );
  }

  async screenshot(options?: ScreenshotOptions): Promise<Uint8Array> {
    const res = await this.runQuery<{ base64: string }>({
      query: 'screenshot',
      full_page: !!options?.fullPage,
    });
    const buf = Buffer.from(res.base64, 'base64');
    if (options?.path) {
      await fs.mkdir(path.dirname(options.path), { recursive: true });
      await fs.writeFile(options.path, buf);
    }
    return buf;
  }

  async dragTo(target: Locator, options?: ForceTimeoutOptions): Promise<void> {
    if (!isLocatorLike(target)) {
      throw new Error('dragTo() requires a PlayRight Locator');
    }
    if (target.sessionId !== this.sessionId) {
      throw new Error('dragTo() target locator must belong to the same Page');
    }
    await this.runAction(
      {
        action: 'drag_to',
        target: target.chain,
        force: !!options?.force,
      },
      options?.timeout
    );
  }

  contentFrame(): FrameLocator {
    return new FrameLocatorImpl(this);
  }

  describe(): string {
    return this.chain.steps
      .map((s) => {
        switch (s.kind) {
          case 'css':
            return `locator(${JSON.stringify(s.selector)})`;
          case 'x_path':
            return `locator(${JSON.stringify('xpath=' + s.expression)})`;
          case 'role':
            return s.name
              ? `getByRole(${JSON.stringify(s.role)}, { name: ${fmtMatcher(s.name)} })`
              : `getByRole(${JSON.stringify(s.role)})`;
          case 'text':
            return `getByText(${fmtMatcher(s.matcher)})`;
          case 'label':
            return `getByLabel(${fmtMatcher(s.matcher)})`;
          case 'placeholder':
            return `getByPlaceholder(${fmtMatcher(s.matcher)})`;
          case 'alt_text':
            return `getByAltText(${fmtMatcher(s.matcher)})`;
          case 'title':
            return `getByTitle(${fmtMatcher(s.matcher)})`;
          case 'test_id':
            return `getByTestId(${fmtMatcher(s.matcher)})`;
          case 'filter':
            return 'filter(...)';
          case 'and':
            return 'and(...)';
          case 'or':
            return 'or(...)';
          case 'nth':
            return s.index === 0 ? 'first()' : s.index === -1 ? 'last()' : `nth(${s.index})`;
          case 'enter_frame':
            return 'contentFrame()';
        }
      })
      .join('.');
  }
}

export class FrameLocatorImpl implements FrameLocator {
  private readonly frameOwner: LocatorImpl;

  constructor(frameOwner: LocatorImpl) {
    this.frameOwner = frameOwner;
  }

  private entered(): LocatorImpl {
    return new LocatorImpl(
      this.frameOwner.client,
      this.frameOwner.sessionId,
      [...this.frameOwner.chain.steps, { kind: 'enter_frame' }],
      this.frameOwner.defaultTimeout,
      this.frameOwner.settleMode,
      this.frameOwner.beforeAction,
      this.frameOwner.onUrlUpdate
    );
  }

  locator(selector: string, options?: LocatorFilterOptions): Locator {
    return this.entered().locator(selector, options);
  }

  frameLocator(selector: string): FrameLocator {
    return new FrameLocatorImpl(this.entered().locator(selector) as LocatorImpl);
  }

  getByRole(role: AriaRole, options?: ByRoleOptions): Locator {
    return this.entered().getByRole(role, options);
  }

  getByText(text: string | RegExp, options?: { exact?: boolean }): Locator {
    return this.entered().getByText(text, options);
  }

  getByLabel(text: string | RegExp, options?: { exact?: boolean }): Locator {
    return this.entered().getByLabel(text, options);
  }

  getByPlaceholder(text: string | RegExp, options?: { exact?: boolean }): Locator {
    return this.entered().getByPlaceholder(text, options);
  }

  getByAltText(text: string | RegExp, options?: { exact?: boolean }): Locator {
    return this.entered().getByAltText(text, options);
  }

  getByTitle(text: string | RegExp, options?: { exact?: boolean }): Locator {
    return this.entered().getByTitle(text, options);
  }

  getByTestId(testId: string | RegExp): Locator {
    return this.entered().getByTestId(testId);
  }

  owner(): Locator {
    return this.frameOwner;
  }

  first(): FrameLocator {
    return new FrameLocatorImpl(this.frameOwner.first() as LocatorImpl);
  }

  last(): FrameLocator {
    return new FrameLocatorImpl(this.frameOwner.last() as LocatorImpl);
  }

  nth(index: number): FrameLocator {
    return new FrameLocatorImpl(this.frameOwner.nth(index) as LocatorImpl);
  }
}

function fmtMatcher(m: StringMatcherPayload): string {
  if (m.match_kind === 'regex') return `/${m.source}/${m.flags}`;
  return JSON.stringify(m.value);
}
