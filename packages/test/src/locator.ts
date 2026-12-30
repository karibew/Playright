import fs from 'node:fs/promises';
import path from 'node:path';
import {
  abortableDelay,
  isPlayRightRpcError,
  isTestAbortedError,
  PlayRightRpcError,
  PlayRightTimeoutError,
  type DaemonSocketClient,
} from './ipc.ts';
import { instrumentApi } from './apiCall.ts';
import { getTestIdAttribute } from './selectors.ts';
import {
  containsJSHandle,
  queryHandleOnHost,
  queryHandlesOnHost,
  type HandleHost,
} from './handles.ts';
import { guessMimeType, normalizeFnSource } from './utils.ts';
import { BROWSER_SERIALIZE_RESULT_EXPR, decodeEvaluateResult } from './evaluateCodec.ts';
import { assertSupportedOptions } from './optionGuard.ts';
import { serializeEvaluateArg } from './serializeArg.ts';
import type {
  AriaRole,
  ByRoleOptions,
  CheckOptions,
  ClickOptions,
  DragToOptions,
  ElementHandle,
  HoverOptions,
  FilePayload,
  FillOptions,
  ForceTimeoutOptions,
  FrameLocator,
  JSHandle,
  Locator,
  LocatorChainPayload,
  LocatorFilterOptions,
  LocatorStepPayload,
  LocatorWaitForOptions,
  ScreenshotOptions,
  SelectOptionOptions,
  SetInputFilesOptions,
  StringMatcherPayload,
  PressOptions,
  TapOptions,
  TimeoutOption,
} from './types.ts';

export const MAX_SCREENSHOT_STYLE_BYTES = 1024 * 1024;

export function buildScreenshotQuery(options?: ScreenshotOptions): Record<string, unknown> {
  let type: 'png' | 'jpeg' = options?.type ?? 'png';
  if (!options?.type && options?.path) {
    const ext = path.extname(options.path).toLowerCase();
    if (ext === '.jpg' || ext === '.jpeg') {
      type = 'jpeg';
    }
  }
  if (options?.quality !== undefined) {
    if (type !== 'jpeg') {
      throw new Error('quality is unsupported for the png screenshots');
    }
    if (
      typeof options.quality !== 'number' ||
      !Number.isFinite(options.quality) ||
      options.quality < 0 ||
      options.quality > 100
    ) {
      throw new Error('quality must be between 0 and 100');
    }
  }
  if (options?.clip !== undefined) {
    const { x, y, width, height } = options.clip;
    if (
      !Number.isFinite(x) ||
      !Number.isFinite(y) ||
      !Number.isFinite(width) ||
      !Number.isFinite(height) ||
      width <= 0 ||
      height <= 0
    ) {
      throw new Error('Clipped area is either empty or outside the resulting image');
    }
  }
  if (options?.style !== undefined) {
    if (typeof options.style !== 'string') {
      throw new Error('screenshot style must be a string');
    }
    if (Buffer.byteLength(options.style, 'utf8') > MAX_SCREENSHOT_STYLE_BYTES) {
      throw new Error(
        `screenshot style exceeds maximum size of ${MAX_SCREENSHOT_STYLE_BYTES} bytes`
      );
    }
  }
  const maskChains = (options?.mask ?? [])
    .filter((m): m is LocatorImpl => isLocatorLike(m))
    .map((m) => m.chain);

  const query: Record<string, unknown> = {
    query: 'screenshot',
    full_page: !!options?.fullPage,
    type,
  };
  if (options?.clip !== undefined) {
    query.clip = {
      x: options.clip.x,
      y: options.clip.y,
      width: options.clip.width,
      height: options.clip.height,
    };
  }
  if (options?.quality !== undefined) {
    query.quality = Math.round(options.quality);
  }
  if (options?.omitBackground !== undefined) {
    query.omit_background = !!options.omitBackground;
  }
  if (maskChains.length > 0) {
    query.mask = maskChains;
  }
  if (options?.maskColor !== undefined) {
    query.mask_color = options.maskColor;
  }
  if (options?.animations !== undefined) {
    query.animations = options.animations;
  }
  if (options?.caret !== undefined) {
    query.caret = options.caret;
  }
  if (options?.scale !== undefined) {
    query.scale = options.scale;
  }
  if (options?.style !== undefined && options.style.length > 0) {
    query.style = options.style;
  }
  return query;
}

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

/**
 * Page-side: sets in-memory files (base64 payloads) on a file input and fires `input` and
 * `change`. Ported from Playwright 1.65 `injectedScript.ts` `setInputFiles` and the checks of
 * `server/dom.ts` (Copyright Microsoft Corporation, Apache License 2.0). Returns an error text.
 */
const SET_INPUT_FILES_FN = `(input, payloads) => {
  // retarget(node, 'follow-label'): a <label> stands for its control.
  if (!input.matches('input, textarea, select') && !input.isContentEditable) {
    input = input.closest('button, [role=button], [role=checkbox], [role=radio]') || input;
  }
  if (!input.matches('a, input, textarea, button, select, option, optgroup, [role=link], [role=button], [role=checkbox], [role=radio]')
      && !input.isContentEditable) {
    const label = input.closest('label');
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

export const LOCATOR_BRAND = Symbol.for('playright.LocatorImpl');

export function isLocatorLike(val: unknown): val is LocatorImpl {
  return (
    val instanceof LocatorImpl ||
    (typeof val === 'object' &&
      val !== null &&
      (val as Record<symbol, unknown>)[LOCATOR_BRAND] === true)
  );
}

export interface LocatorHandlerHooks {
  hasLocatorHandlers: () => boolean;
  isRunningLocatorHandler: () => boolean;
  runLocatorHandlers: (deadline: number, ranNoWaitAfter: Set<object>) => Promise<boolean>;
}

const RETRYABLE_ACTION_CODES = new Set([
  'ELEMENT_NOT_FOUND',
  'ELEMENT_NOT_VISIBLE',
  'ELEMENT_DISABLED',
  'ELEMENT_OBSCURED',
  'ELEMENT_NOT_STABLE',
  'STALE_REF',
]);

function isRetryableActionError(err: unknown): boolean {
  if (isTestAbortedError(err)) return false;
  return isPlayRightRpcError(err) && RETRYABLE_ACTION_CODES.has(err.code);
}

/**
 * Splits a Playwright selector on top-level `>>` combinators (outside quotes,
 * parentheses, and brackets).
 */
function splitChainedSelector(selector: string): string[] {
  const parts: string[] = [];
  let br = 0;
  let pr = 0;
  let q = '';
  let start = 0;
  for (let i = 0; i < selector.length; i++) {
    const c = selector[i];
    if (q) {
      if (c === '\\') i++;
      else if (c === q) q = '';
      continue;
    }
    if (c === '\\') {
      i++;
      continue;
    }
    if (c === '"' || c === "'") {
      q = c;
      continue;
    }
    if (c === '[') {
      br++;
      continue;
    }
    if (c === ']') {
      if (br > 0) br--;
      continue;
    }
    if (c === '(') {
      pr++;
      continue;
    }
    if (c === ')') {
      if (pr > 0) pr--;
      continue;
    }
    if (br === 0 && pr === 0 && c === '>' && selector[i + 1] === '>') {
      const part = selector.slice(start, i).trim();
      if (part) parts.push(part);
      i++;
      start = i + 1;
    }
  }
  const tail = selector.slice(start).trim();
  if (tail) parts.push(tail);
  return parts;
}

/** Parses `/pattern/flags` regex syntax used by Playwright `text=/.../` and `:has-text(/.../)`. */
function parseSelectorRegex(raw: string): RegExp | null {
  const s = raw.trim();
  const m = s.match(/^\/((?:\\.|[^\\/])+)\/([gimsuyd]*)$/);
  if (!m) return null;
  try {
    return new RegExp(m[1], m[2]);
  } catch {
    return null;
  }
}

/** Returns true if `rest` contains any top-level CSS combinator (` `, `>`, `+`, `~`, `,`). */
function hasTopLevelCombinator(rest: string): boolean {
  let br = 0;
  let pr = 0;
  let q = '';
  for (let i = 0; i < rest.length; i++) {
    const c = rest[i];
    if (q) {
      if (c === '\\') i++;
      else if (c === q) q = '';
      continue;
    }
    if (c === '\\') {
      i++;
      continue;
    }
    if (c === '"' || c === "'") q = c;
    else if (c === '[') br++;
    else if (c === ']' && br > 0) br--;
    else if (c === '(') pr++;
    else if (c === ')' && pr > 0) pr--;
    else if (br === 0 && pr === 0 && (/\s/.test(c) || c === '>' || c === '+' || c === '~' || c === ',')) {
      return true;
    }
  }
  return false;
}

/** Parses a quoted or unquoted argument inside `:has-text(...)` / `:text(...)` / `text=...`. */
function unquoteSelectorText(raw: string): { value: string; quoted: boolean } {
  const s = raw.trim();
  if (s.length >= 2 && ((s[0] === '"' && s[s.length - 1] === '"') || (s[0] === "'" && s[s.length - 1] === "'"))) {
    const quote = s[0];
    let out = '';
    for (let i = 1; i < s.length - 1; i++) {
      if (s[i] === '\\' && i + 1 < s.length - 1) {
        const next = s[++i];
        out += next === 'n' ? '\n' : next === 't' ? '\t' : next === 'r' ? '\r' : next === quote ? quote : next;
      } else {
        out += s[i];
      }
    }
    return { value: out, quoted: true };
  }
  return { value: s, quoted: false };
}

/**
 * Extracts Playwright text pseudo-classes (`:has-text(...)`, `:text(...)`, `:text-is(...)`)
 * from the trailing compound of a single CSS selector segment (never inside parentheses
 * like `:not(...)` and never across comma-separated lists or ancestor combinators).
 */
function extractTextPseudos(segment: string): {
  css: string;
  pseudos: Array<{ kind: 'has-text' | 'text' | 'text-is'; value: string | RegExp }>;
} {
  // Bail out on top-level comma lists so `a:has-text("x"), b:has-text("y")` is not corrupted.
  {
    let br = 0;
    let pr = 0;
    let q = '';
    for (let i = 0; i < segment.length; i++) {
      const c = segment[i];
      if (q) {
        if (c === '\\') i++;
        else if (c === q) q = '';
        continue;
      }
      if (c === '\\') {
        i++;
        continue;
      }
      if (c === '"' || c === "'") q = c;
      else if (c === '[') br++;
      else if (c === ']' && br > 0) br--;
      else if (c === '(') pr++;
      else if (c === ')' && pr > 0) pr--;
      else if (br === 0 && pr === 0 && c === ',') {
        return { css: segment.trim(), pseudos: [] };
      }
    }
  }

  const pseudos: Array<{ kind: 'has-text' | 'text' | 'text-is'; value: string | RegExp }> = [];
  let out = '';
  let br = 0;
  let pr = 0;
  let q = '';
  let i = 0;
  while (i < segment.length) {
    const c = segment[i];
    if (q) {
      out += c;
      if (c === '\\' && i + 1 < segment.length) {
        out += segment[++i];
      } else if (c === q) {
        q = '';
      }
      i++;
      continue;
    }
    if (c === '\\' && i + 1 < segment.length) {
      out += c + segment[++i];
      i++;
      continue;
    }
    if (c === '"' || c === "'") {
      q = c;
      out += c;
      i++;
      continue;
    }
    if (c === '[') {
      br++;
      out += c;
      i++;
      continue;
    }
    if (c === ']') {
      if (br > 0) br--;
      out += c;
      i++;
      continue;
    }
    if (c === '(') {
      pr++;
      out += c;
      i++;
      continue;
    }
    if (c === ')') {
      if (pr > 0) pr--;
      out += c;
      i++;
      continue;
    }
    if (br === 0 && pr === 0 && c === ':') {
      let matched: 'has-text' | 'text-is' | 'text' | null = null;
      let prefixLen = 0;
      if (segment.startsWith(':has-text(', i)) {
        matched = 'has-text';
        prefixLen = ':has-text('.length;
      } else if (segment.startsWith(':text-is(', i)) {
        matched = 'text-is';
        prefixLen = ':text-is('.length;
      } else if (segment.startsWith(':text(', i)) {
        matched = 'text';
        prefixLen = ':text('.length;
      }
      if (matched) {
        let j = i + prefixLen;
        let depth = 1;
        let pq = '';
        while (j < segment.length && depth > 0) {
          const pc = segment[j];
          if (pq) {
            if (pc === '\\') j++;
            else if (pc === pq) pq = '';
          } else if (pc === '"' || pc === "'") {
            pq = pc;
          } else if (pc === '(') {
            depth++;
          } else if (pc === ')') {
            depth--;
            if (depth === 0) break;
          }
          j++;
        }
        if (depth === 0) {
          const rest = segment.slice(j + 1).trim();
          if (!hasTopLevelCombinator(rest)) {
            const inner = segment.slice(i + prefixLen, j);
            const { value, quoted } = unquoteSelectorText(inner);
            const regexVal = !quoted && matched !== 'text-is' ? parseSelectorRegex(inner) : null;
            pseudos.push({ kind: matched, value: regexVal ?? value });
            i = j + 1;
            continue;
          }
        }
      }
    }
    out += c;
    i++;
  }
  return { css: out.trim(), pseudos };
}

function parseNthMatchSegment(segment: string): { subSel: string; index: number } | null {
  if (!segment.startsWith(':nth-match(') || !segment.endsWith(')')) return null;
  // Verify the opening `(` at index 10 matches the final `)`.
  let depth = 0;
  let br = 0;
  let q = '';
  let commaIdx = -1;
  for (let i = ':nth-match('.length - 1; i < segment.length; i++) {
    const c = segment[i];
    if (q) {
      if (c === '\\') i++;
      else if (c === q) q = '';
      continue;
    }
    if (c === '"' || c === "'") {
      q = c;
      continue;
    }
    if (c === '[') br++;
    else if (c === ']' && br > 0) br--;
    else if (c === '(') depth++;
    else if (c === ')') {
      depth--;
      if (depth === 0 && i !== segment.length - 1) return null;
    } else if (depth === 1 && br === 0 && c === ',') {
      commaIdx = i;
    }
  }
  if (depth !== 0 || commaIdx < 0) return null;
  const subSel = segment.slice(':nth-match('.length, commaIdx).trim();
  const idxOneBased = Number(segment.slice(commaIdx + 1, -1).trim());
  if (!subSel || !Number.isInteger(idxOneBased) || idxOneBased < 1) return null;
  return { subSel, index: idxOneBased - 1 };
}

/**
 * Converts a Playwright selector string (supporting `>>` chaining, `:nth-match(sel, N)`,
 * `:has-text(...)`, `:text(...)`, `:text-is(...)`, `text=...`, `xpath=...`, `nth=N`,
 * `id=...`, `data-testid=...`, `data-test-id=...`, `data-test=...`, and `css=...`)
 * into PlayRight `LocatorStepPayload[]`.
 */
export function selectorToSteps(rawSelector: string): LocatorStepPayload[] {
  const trimmed = rawSelector.trim();
  const parts = splitChainedSelector(trimmed);
  if (parts.length === 0) {
    return [{ kind: 'css', selector: rawSelector }];
  }

  const steps: LocatorStepPayload[] = [];
  for (const part of parts) {
    const nthMatch = parseNthMatchSegment(part);
    if (nthMatch) {
      steps.push(...selectorToSteps(nthMatch.subSel), { kind: 'nth', index: nthMatch.index });
      continue;
    }
    if (part.startsWith('xpath=') || part.startsWith('//') || part.startsWith('..')) {
      steps.push({
        kind: 'x_path',
        expression: part.startsWith('xpath=') ? part.slice(6) : part,
      });
      continue;
    }
    if (part.startsWith('nth=')) {
      const rawIdx = part.slice(4).trim();
      const idx = Math.trunc(Number(rawIdx));
      if (rawIdx !== '' && Number.isFinite(idx)) {
        steps.push({ kind: 'nth', index: idx });
        continue;
      }
    }
    if (part === 'visible=true' || part === 'visible=false') {
      steps.push({ kind: 'filter', visible: part === 'visible=true' });
      continue;
    }
    const attrEngineMatch = part.match(/^(id|data-testid|data-test-id|data-test)=(.*)$/s);
    if (attrEngineMatch) {
      const attrName = attrEngineMatch[1];
      const { value } = unquoteSelectorText(attrEngineMatch[2]);
      steps.push({ kind: 'test_id', attribute: attrName, matcher: toStringMatcher(value, true) });
      continue;
    }
    if (part.startsWith('text=')) {
      const body = part.slice(5);
      const { value, quoted } = unquoteSelectorText(body);
      const regexVal = !quoted ? parseSelectorRegex(body) : null;
      steps.push({
        kind: 'text',
        matcher: toStringMatcher(regexVal ?? value, quoted),
        exact: quoted,
      });
      continue;
    }
    const cssPart = part.startsWith('css=') ? part.slice(4).trim() : part;
    const { css, pseudos } = extractTextPseudos(cssPart);
    if (pseudos.length === 0) {
      steps.push({ kind: 'css', selector: cssPart });
      continue;
    }
    const pseudoFilterMatcher = (p: { kind: 'has-text' | 'text' | 'text-is'; value: string | RegExp }) => {
      if (p.kind === 'text-is' && typeof p.value === 'string') {
        const escaped = p.value
          .trim()
          .split(/\s+/)
          .filter(Boolean)
          .map((tok) => tok.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'))
          .join('\\s+');
        return toStringMatcher(new RegExp(`^\\s*${escaped}\\s*$`), true);
      }
      return toStringMatcher(p.value, false);
    };
    if (css) {
      steps.push({ kind: 'css', selector: css });
      for (const p of pseudos) {
        steps.push({ kind: 'filter', has_text: pseudoFilterMatcher(p) });
      }
    } else {
      const first = pseudos[0];
      const exact = first.kind === 'text-is';
      steps.push({
        kind: 'text',
        matcher: toStringMatcher(first.value, exact),
        exact,
      });
      for (const p of pseudos.slice(1)) {
        steps.push({ kind: 'filter', has_text: pseudoFilterMatcher(p) });
      }
    }
  }
  return steps;
}

export class LocatorImpl implements Locator {
  readonly [LOCATOR_BRAND] = true;
  readonly chain: LocatorChainPayload;
  readonly client: DaemonSocketClient;
  readonly sessionId: string;
  readonly defaultTimeoutProvider: number | (() => number);
  readonly settleMode: string;
  readonly beforeAction?: () => Promise<void>;
  readonly onUrlUpdate?: (url: string) => void;
  readonly handlerHooks?: LocatorHandlerHooks;
  readonly handleHost?: HandleHost;
  readonly ownerPage?: Page;
  readonly hasExplicitTimeout?: () => boolean;
  readonly customDescription?: string;

  get defaultTimeout(): number {
    return typeof this.defaultTimeoutProvider === 'function'
      ? this.defaultTimeoutProvider()
      : this.defaultTimeoutProvider;
  }

  constructor(
    client: DaemonSocketClient,
    sessionId: string,
    steps: LocatorStepPayload[],
    defaultTimeout: number | (() => number) = 5000,
    settleMode = 'navigation',
    beforeAction?: () => Promise<void>,
    onUrlUpdate?: (url: string) => void,
    handlerHooks?: LocatorHandlerHooks,
    handleHost?: HandleHost,
    ownerPage?: Page,
    hasExplicitTimeout?: () => boolean,
    customDescription?: string
  ) {
    this.client = client;
    this.sessionId = sessionId;
    this.chain = { steps };
    this.defaultTimeoutProvider = defaultTimeout;
    this.settleMode = settleMode;
    this.beforeAction = beforeAction;
    this.onUrlUpdate = onUrlUpdate;
    this.handlerHooks = handlerHooks;
    this.handleHost = handleHost;
    this.ownerPage = ownerPage;
    this.hasExplicitTimeout = hasExplicitTimeout;
    this.customDescription = customDescription;
  }

  private append(step: LocatorStepPayload): LocatorImpl {
    return new LocatorImpl(
      this.client,
      this.sessionId,
      [...this.chain.steps, step],
      this.defaultTimeoutProvider,
      this.settleMode,
      this.beforeAction,
      this.onUrlUpdate,
      this.handlerHooks,
      this.handleHost,
      this.ownerPage,
      this.hasExplicitTimeout
    );
  }

  page(): Page {
    if (!this.ownerPage) {
      throw new Error('locator.page(): locator is not associated with a Page');
    }
    return this.ownerPage;
  }

  locator(selector: string, options?: LocatorFilterOptions): Locator {
    let next: LocatorImpl = this;
    for (const step of selectorToSteps(selector)) {
      next = next.append(step);
    }
    if (options) {
      next = next.filter(options) as LocatorImpl;
    }
    return next;
  }

  getByRole(role: AriaRole, options?: ByRoleOptions): Locator {
    assertSupportedOptions('locator.getByRole', options);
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
    assertSupportedOptions('locator.getByText', options);
    const exact = !!options?.exact;
    return this.append({
      kind: 'text',
      matcher: toStringMatcher(text, exact),
      exact,
    });
  }

  getByLabel(text: string | RegExp, options?: { exact?: boolean }): Locator {
    assertSupportedOptions('locator.getByLabel', options);
    const exact = !!options?.exact;
    return this.append({
      kind: 'label',
      matcher: toStringMatcher(text, exact),
      exact,
    });
  }

  getByPlaceholder(text: string | RegExp, options?: { exact?: boolean }): Locator {
    assertSupportedOptions('locator.getByPlaceholder', options);
    const exact = !!options?.exact;
    return this.append({
      kind: 'placeholder',
      matcher: toStringMatcher(text, exact),
      exact,
    });
  }

  getByAltText(text: string | RegExp, options?: { exact?: boolean }): Locator {
    assertSupportedOptions('locator.getByAltText', options);
    const exact = !!options?.exact;
    return this.append({
      kind: 'alt_text',
      matcher: toStringMatcher(text, exact),
      exact,
    });
  }

  getByTitle(text: string | RegExp, options?: { exact?: boolean }): Locator {
    assertSupportedOptions('locator.getByTitle', options);
    const exact = !!options?.exact;
    return this.append({
      kind: 'title',
      matcher: toStringMatcher(text, exact),
      exact,
    });
  }

  getByTestId(testId: string | RegExp): Locator {
    const attr = getTestIdAttribute();
    return this.append({
      kind: 'test_id',
      matcher: toStringMatcher(testId, true),
      ...(attr !== 'data-testid' ? { attribute: attr } : {}),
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
    assertSupportedOptions('locator.filter', options);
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
      visible: options.visible,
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
    const n = Math.trunc(Number(index));
    if (!Number.isFinite(n)) {
      throw new TypeError(`locator.nth: expected a finite integer index, received ${String(index)}`);
    }
    return this.append({ kind: 'nth', index: n });
  }

  /** Tells the active test which locator failed, so reporters can name it, and enriches bare RPC errors with call log context. */
  private noteFailure(err: unknown, actionLabel?: string, timeoutMs?: number): never {
    const ctx = (globalThis as Record<string, unknown>).__playrightExpectContext as
      | { lastFailedLocator?: string; lastNearMatches?: unknown }
      | null
      | undefined;
    if (ctx && isPlayRightRpcError(err)) {
      ctx.lastFailedLocator = this._describe();
      if (err.nearMatches) ctx.lastNearMatches = err.nearMatches;
    }
    if (
      actionLabel &&
      isPlayRightRpcError(err) &&
      !err.message.includes('Call log:') &&
      (err.code === 'ELEMENT_DISABLED' ||
        err.code === 'ELEMENT_NOT_VISIBLE' ||
        err.code === 'ELEMENT_NOT_STABLE' ||
        err.code === 'ELEMENT_OBSCURED')
    ) {
      const orig = err.message;
      const toStr = timeoutMs !== undefined ? ` (timeout ${timeoutMs}ms)` : '';
      const enriched =
        `locator.${actionLabel}: ${orig}${toStr}\n` +
        `Call log:\n` +
        `  - waiting for ${this.toString()}\n` +
        `  - ${orig}`;
      err.message = enriched;
      if (typeof err.stack === 'string') {
        const idx = err.stack.indexOf(orig);
        if (idx >= 0) {
          err.stack = `${err.stack.slice(0, idx)}${enriched}${err.stack.slice(idx + orig.length)}`;
        }
      }
    } else if (
      this.customDescription &&
      err instanceof Error &&
      !isTestAbortedError(err) &&
      !err.message.includes(this.customDescription)
    ) {
      const orig = err.message;
      const prefix = actionLabel ? `locator.${actionLabel}` : 'locator';
      const toStr = timeoutMs !== undefined ? ` (timeout ${timeoutMs}ms)` : '';
      const enriched =
        `${prefix}: ${orig}${toStr}\n` +
        `Call log:\n` +
        `  - waiting for ${this.toString()}`;
      err.message = enriched;
      if (typeof err.stack === 'string') {
        const idx = err.stack.indexOf(orig);
        if (idx >= 0) {
          err.stack = `${err.stack.slice(0, idx)}${enriched}${err.stack.slice(idx + orig.length)}`;
        }
      }
    }
    throw err;
  }

  private async sendLocatorAction(
    action: unknown,
    timeoutMs: number,
    noWaitAfter?: boolean
  ): Promise<unknown> {
    const resp = await this.client.send(this.sessionId, 'locator_action', {
      locator: this.chain,
      action,
      timeout_ms: timeoutMs,
      settle_mode: noWaitAfter ? 'none' : this.settleMode,
    });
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

  /** `noWaitAfter`: the action returns without waiting for anything after it. */
  private async runAction(action: unknown, timeout?: number, noWaitAfter?: boolean): Promise<unknown> {
    if (this.beforeAction) {
      await this.beforeAction();
    }
    const rawTimeout = timeout ?? this.defaultTimeout;
    const timeoutMs = rawTimeout === 0 ? 300_000 : rawTimeout;
    const force =
      typeof action === 'object' &&
      action !== null &&
      (action as { force?: boolean }).force === true;

    const hooks = this.handlerHooks;
    const useHandlers =
      !force && !!hooks && hooks.hasLocatorHandlers() && !hooks.isRunningLocatorHandler();

    const actionName =
      typeof action === 'object' && action !== null && typeof (action as { action?: unknown }).action === 'string'
        ? String((action as { action: string }).action)
        : undefined;

    if (!useHandlers) {
      return await this.sendLocatorAction(action, timeoutMs, noWaitAfter).catch((err) =>
        this.noteFailure(err, actionName, timeoutMs)
      );
    }

    const deadline = Date.now() + timeoutMs;
    const ranNoWaitAfter = new Set<object>();
    await hooks.runLocatorHandlers(deadline, ranNoWaitAfter);

    const SLICE_MS = 300;
    while (true) {
      const remaining = Math.max(1, deadline - Date.now());
      const handlersActive = hooks.hasLocatorHandlers();
      const attemptTimeout = handlersActive ? Math.min(remaining, SLICE_MS) : remaining;
      try {
        return await this.sendLocatorAction(action, attemptTimeout, noWaitAfter);
      } catch (err) {
        if (!handlersActive || !isRetryableActionError(err) || Date.now() >= deadline) {
          this.noteFailure(err, actionName, timeoutMs);
        }
        await hooks.runLocatorHandlers(deadline, ranNoWaitAfter);
        if (Date.now() >= deadline) {
          this.noteFailure(err, actionName, timeoutMs);
        }
      }
    }
  }

  private async runQuery<T>(query: unknown, timeout?: number, allowZero = false): Promise<T> {
    const rawTimeout = timeout ?? this.defaultTimeout;
    const timeoutMs = allowZero && rawTimeout === 0 ? 0 : rawTimeout === 0 ? 300_000 : rawTimeout;
    const resp = await this.client
      .send(this.sessionId, 'locator_query', {
        locator: this.chain,
        query,
        timeout_ms: timeoutMs,
      })
      .catch((err) => this.noteFailure(err));
    return resp.data?.payload as T;
  }

  private async runEvaluate<R>(
    kind: 'evaluate' | 'evaluate_all',
    fn: ((...args: any[]) => unknown) | string,
    arg: unknown,
    timeout?: number,
    allowZero = false
  ): Promise<R> {
    const fnSrc = typeof fn === 'function' ? normalizeFnSource(fn.toString()) : fn;
    const argExpr = arg !== undefined ? serializeEvaluateArg(arg) : 'undefined';
    const wrappedExpr =
      `async (__prTarget) => { const __v = await (${fnSrc})(__prTarget, ${argExpr}); return (${BROWSER_SERIALIZE_RESULT_EXPR})(__v); }`;
    const boxed = await this.runQuery<
      { __pr_val?: R; __pr_undef?: 1; __pr_eval_error?: string } | null
    >(
      {
        query: kind,
        expression: wrappedExpr,
        arg: null,
      },
      timeout,
      allowZero || kind === 'evaluate_all'
    );
    if (boxed && typeof boxed === 'object') {
      if (typeof boxed.__pr_eval_error === 'string') {
        throw new Error(`${this._describe()}.${kind === 'evaluate' ? 'evaluate' : 'evaluateAll'}: ${boxed.__pr_eval_error}`);
      }
      if ('__pr_val' in boxed) return decodeEvaluateResult(boxed.__pr_val) as R;
    }
    return undefined as R;
  }

  /** Internal single-shot probe (timeout_ms: 0) for expect.ts polling loops. */
  async evaluateImmediate<R, Arg = unknown>(
    fn: ((element: any, arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R> {
    return this.runEvaluate<R>('evaluate', fn, arg, 0, true);
  }

  async evaluate<R, Arg = unknown>(
    fn: ((element: any, arg: Arg) => R | Promise<R>) | string,
    arg?: Arg,
    options?: TimeoutOption
  ): Promise<R> {
    if (arg !== undefined && containsJSHandle(arg) && this.handleHost) {
      const handle = await this.elementHandle(options);
      if (!handle) {
        throw new Error(`${this._describe()}.evaluate: Element not found`);
      }
      try {
        return await handle.evaluate<R, Arg>(fn, arg);
      } finally {
        await handle.dispose();
      }
    }
    return this.runEvaluate<R>('evaluate', fn, arg, options?.timeout);
  }

  async evaluateAll<R, Arg = unknown>(
    fn: ((elements: any[], arg: Arg) => R | Promise<R>) | string,
    arg?: Arg
  ): Promise<R> {
    return this.runEvaluate<R>('evaluate_all', fn, arg, 0);
  }

  async evaluateHandle<R, Arg = unknown>(
    fn: ((element: any, arg: Arg) => R | Promise<R>) | string,
    arg?: Arg,
    options?: TimeoutOption
  ): Promise<JSHandle<Awaited<R>>> {
    const handle = await this.elementHandle(options);
    if (!handle) {
      throw new Error(`${this._describe()}.evaluateHandle: Element not found`);
    }
    try {
      return await handle.evaluateHandle<R, Arg>(fn, arg as Arg);
    } finally {
      await handle.dispose();
    }
  }

  private async resolveFrameChainForHandle(): Promise<{
    frameId?: string;
    locator: LocatorChainPayload;
  } | null> {
    if (!this.handleHost) return null;
    const steps = this.chain.steps;
    const hasEnterFrame = steps.some((s) => s.kind === 'enter_frame');
    if (!hasEnterFrame) {
      return { frameId: undefined, locator: this.chain };
    }
    let currentFrameId: string | undefined;
    let segment: LocatorStepPayload[] = [];
    for (const step of steps) {
      if (step.kind === 'enter_frame') {
        const iframeEl = await queryHandleOnHost(this.handleHost, '', {
          frameId: currentFrameId,
          locator: { steps: segment },
          strict: false,
        });
        if (!iframeEl) return null;
        try {
          const cf = await iframeEl.contentFrame();
          const fid = (cf as { frameId?: string } | null)?.frameId;
          if (!fid) return null;
          currentFrameId = fid;
        } finally {
          await iframeEl.dispose().catch(() => {});
        }
        segment = [];
      } else {
        segment.push(step);
      }
    }
    return { frameId: currentFrameId, locator: { steps: segment } };
  }

  async elementHandle(options?: TimeoutOption): Promise<ElementHandle | null> {
    if (!this.handleHost) {
      throw new Error('locator.elementHandle: missing handle host');
    }
    const hasEnterFrame = this.chain.steps.some((s) => s.kind === 'enter_frame');
    if (!hasEnterFrame) {
      await this.waitFor({ state: 'attached', timeout: options?.timeout });
      return queryHandleOnHost(this.handleHost, '', { locator: this.chain, strict: false });
    }
    const rawTimeout = options?.timeout ?? this.defaultTimeout;
    const timeoutMs = rawTimeout === 0 ? 300_000 : rawTimeout;
    const deadline = rawTimeout === 0 ? Infinity : Date.now() + timeoutMs;
    while (true) {
      const resolved = await this.resolveFrameChainForHandle();
      if (resolved) {
        const el = await queryHandleOnHost(this.handleHost, '', {
          frameId: resolved.frameId,
          locator: resolved.locator,
          strict: false,
        });
        if (el) return el;
      }
      if (Date.now() >= deadline) {
        throw new Error(
          `locator.elementHandle: Timeout ${timeoutMs}ms exceeded waiting for ${this._describe()}`
        );
      }
      await abortableDelay(Number.isFinite(deadline) ? Math.min(25, Math.max(1, deadline - Date.now())) : 25);
    }
  }

  async elementHandles(): Promise<ElementHandle[]> {
    if (!this.handleHost) {
      throw new Error('locator.elementHandles: missing handle host');
    }
    const resolved = await this.resolveFrameChainForHandle();
    if (!resolved) return [];
    return queryHandlesOnHost(this.handleHost, '', {
      frameId: resolved.frameId,
      locator: resolved.locator,
    });
  }

  async click(options?: ClickOptions): Promise<void> {
    assertSupportedOptions('locator.click', options);
    const delayMs =
      typeof options?.delay === 'number' && Number.isFinite(options.delay) && options.delay > 0
        ? Math.round(options.delay)
        : 0;
    await this.runAction(
      {
        action: 'click',
        button: options?.button ?? 'left',
        click_count: options?.clickCount ?? 1,
        ...(delayMs > 0 ? { delay_ms: delayMs } : {}),
        force: !!options?.force,
        modifiers: options?.modifiers ?? [],
        trial: !!options?.trial,
        ...(options?.position ? { position: options.position } : {}),
      },
      options?.timeout,
      options?.noWaitAfter
    );
  }

  async dblclick(options?: ClickOptions): Promise<void> {
    assertSupportedOptions('locator.dblclick', options);
    const delayMs =
      typeof options?.delay === 'number' && Number.isFinite(options.delay) && options.delay > 0
        ? Math.round(options.delay)
        : 0;
    await this.runAction(
      {
        action: 'click',
        button: options?.button ?? 'left',
        click_count: 2,
        ...(delayMs > 0 ? { delay_ms: delayMs } : {}),
        force: !!options?.force,
        modifiers: options?.modifiers ?? [],
        trial: !!options?.trial,
        ...(options?.position ? { position: options.position } : {}),
      },
      options?.timeout,
      // Playwright's dblclick waits for no navigation; honor explicit noWaitAfter when supplied.
      options?.noWaitAfter ?? (this.settleMode === 'navigation')
    );
  }

  async fill(value: string, options?: FillOptions): Promise<void> {
    assertSupportedOptions('locator.fill', options);
    await this.runAction(
      { action: 'fill', value, force: !!options?.force },
      options?.timeout,
      options?.noWaitAfter
    );
  }

  async clear(options?: TimeoutOption): Promise<void> {
    assertSupportedOptions('locator.clear', options);
    await this.runAction({ action: 'clear' }, options?.timeout);
  }

  async press(key: string, options?: PressOptions): Promise<void> {
    assertSupportedOptions('locator.press', options);
    await this.runAction({ action: 'press', key }, options?.timeout, options?.noWaitAfter);
  }

  async pressSequentially(
    text: string,
    options?: { delay?: number; timeout?: number }
  ): Promise<void> {
    assertSupportedOptions('locator.pressSequentially', options);
    await this.runAction(
      { action: 'press_sequentially', text, delay_ms: options?.delay ?? 0 },
      options?.timeout
    );
  }

  /** @deprecated Use `pressSequentially` or `fill` instead. Kept for Playwright parity (#195). */
  async type(
    text: string,
    options?: { delay?: number; noWaitAfter?: boolean; timeout?: number }
  ): Promise<void> {
    assertSupportedOptions('locator.type', options);
    await this.runAction(
      { action: 'press_sequentially', text, delay_ms: options?.delay ?? 0 },
      options?.timeout,
      options?.noWaitAfter
    );
  }

  /** Dispatches a DOM event on the matched element (Playwright parity, #198). */
  async dispatchEvent(
    type: string,
    eventInit?: unknown,
    options?: TimeoutOption
  ): Promise<void> {
    assertSupportedOptions('locator.dispatchEvent', options);
    await this.evaluate(
      (el, arg: { type: string; eventInit?: unknown }) => {
        const { type: evType, eventInit: rawInit } = arg;
        const win = el.ownerDocument?.defaultView || window;
        const init: Record<string, unknown> = {
          bubbles: true,
          cancelable: true,
          composed: true,
          ...(rawInit && typeof rawInit === 'object' ? (rawInit as Record<string, unknown>) : {}),
        };
        const lower = evType.toLowerCase();
        let ev: Event;
        if (
          lower === 'click' ||
          lower === 'dblclick' ||
          lower === 'mousedown' ||
          lower === 'mouseup' ||
          lower === 'mousemove' ||
          lower === 'mouseover' ||
          lower === 'mouseout' ||
          lower === 'mouseenter' ||
          lower === 'mouseleave' ||
          lower === 'contextmenu' ||
          lower === 'auxclick'
        ) {
          ev = new win.MouseEvent(evType, init);
        } else if (lower.startsWith('pointer') || lower === 'gotpointercapture' || lower === 'lostpointercapture') {
          ev = typeof win.PointerEvent === 'function' ? new win.PointerEvent(evType, init) : new win.MouseEvent(evType, init);
        } else if (lower === 'wheel') {
          ev = typeof win.WheelEvent === 'function' ? new win.WheelEvent(evType, init) : new win.MouseEvent(evType, init);
        } else if (lower === 'keydown' || lower === 'keyup' || lower === 'keypress') {
          ev = new win.KeyboardEvent(evType, init);
        } else if (lower === 'focus' || lower === 'blur' || lower === 'focusin' || lower === 'focusout') {
          ev = new win.FocusEvent(evType, init);
        } else if (lower === 'input' || lower === 'beforeinput') {
          ev = typeof win.InputEvent === 'function' ? new win.InputEvent(evType, init) : new win.Event(evType, init);
        } else if (lower.startsWith('touch')) {
          ev = typeof win.TouchEvent === 'function' ? new win.TouchEvent(evType, init) : new win.Event(evType, init);
        } else if (lower.startsWith('drag') || lower === 'drop') {
          ev = typeof win.DragEvent === 'function' ? new win.DragEvent(evType, init) : new win.Event(evType, init);
        } else if (lower === 'copy' || lower === 'cut' || lower === 'paste') {
          ev = typeof win.ClipboardEvent === 'function' ? new win.ClipboardEvent(evType, init) : new win.Event(evType, init);
        } else if (lower.startsWith('composition')) {
          ev = typeof win.CompositionEvent === 'function' ? new win.CompositionEvent(evType, init) : new win.Event(evType, init);
        } else if ('detail' in init) {
          ev = new win.CustomEvent(evType, init);
        } else {
          ev = new win.Event(evType, init);
        }
        el.dispatchEvent(ev);
      },
      { type, eventInit },
      options
    );
  }

  async selectOption(
    values:
      | string
      | string[]
      | { label?: string; value?: string; index?: number }
      | Array<{ label?: string; value?: string; index?: number }>,
    options?: SelectOptionOptions
  ): Promise<string[]> {
    assertSupportedOptions('locator.selectOption', options);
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
      {
        action: 'select_option',
        values: stringValues,
        specs,
        force: !!options?.force,
      },
      options?.timeout,
      options?.noWaitAfter
    );
    if (Array.isArray(payload)) {
      return payload.map((x) => String(x));
    }
    return stringValues;
  }

  async check(options?: CheckOptions): Promise<void> {
    assertSupportedOptions('locator.check', options);
    await this.runAction(
      {
        action: 'check',
        force: !!options?.force,
        trial: !!options?.trial,
        ...(options?.position ? { position: options.position } : {}),
      },
      options?.timeout,
      options?.noWaitAfter
    );
  }

  async uncheck(options?: CheckOptions): Promise<void> {
    assertSupportedOptions('locator.uncheck', options);
    await this.runAction(
      {
        action: 'uncheck',
        force: !!options?.force,
        trial: !!options?.trial,
        ...(options?.position ? { position: options.position } : {}),
      },
      options?.timeout,
      options?.noWaitAfter
    );
  }

  /** `check()` or `uncheck()`, as Playwright's `setChecked`. */
  async setChecked(checked: boolean, options?: CheckOptions): Promise<void> {
    assertSupportedOptions('locator.setChecked', options);
    if (checked) await this.check(options);
    else await this.uncheck(options);
  }

  async hover(options?: HoverOptions): Promise<void> {
    assertSupportedOptions('locator.hover', options);
    await this.runAction(
      {
        action: 'hover',
        force: !!options?.force,
        modifiers: options?.modifiers ?? [],
        trial: !!options?.trial,
        ...(options?.position ? { position: options.position } : {}),
      },
      options?.timeout,
      options?.noWaitAfter
    );
  }

  async focus(options?: TimeoutOption): Promise<void> {
    assertSupportedOptions('locator.focus', options);
    await this.runAction({ action: 'focus' }, options?.timeout);
  }

  async blur(options?: TimeoutOption): Promise<void> {
    assertSupportedOptions('locator.blur', options);
    await this.runAction({ action: 'blur' }, options?.timeout);
  }

  async tap(options?: TapOptions): Promise<void> {
    assertSupportedOptions('locator.tap', options);
    await this.runAction(
      {
        action: 'tap',
        force: !!options?.force,
        modifiers: options?.modifiers ?? [],
        trial: !!options?.trial,
        ...(options?.position ? { position: options.position } : {}),
      },
      options?.timeout,
      options?.noWaitAfter
    );
  }

  async selectText(options?: ForceTimeoutOptions): Promise<void> {
    assertSupportedOptions('locator.selectText', options);
    await this.runAction(
      { action: 'select_text', force: !!options?.force },
      options?.timeout
    );
  }

  async highlight(): Promise<void> {
    await this.runAction({ action: 'highlight' });
  }

  async scrollIntoViewIfNeeded(options?: TimeoutOption): Promise<void> {
    assertSupportedOptions('locator.scrollIntoViewIfNeeded', options);
    await this.runAction({ action: 'scroll_into_view' }, options?.timeout);
  }

  async setInputFiles(
    files: string | FilePayload | Array<string | FilePayload>,
    options?: SetInputFilesOptions
  ): Promise<void> {
    assertSupportedOptions('locator.setInputFiles', options);
    const list = Array.isArray(files) ? files : [files];
    const hasPaths = list.some((f) => typeof f === 'string');
    if (hasPaths && !list.every((f) => typeof f === 'string')) {
      throw new Error('File paths cannot be mixed with buffers');
    }
    if (!hasPaths) {
      // In-memory files, or `[]` to clear the selection: built in the page, as Playwright does.
      const payloads = (list as FilePayload[]).map((f) => {
        if (!f || typeof f !== 'object' || typeof f.name !== 'string' || f.buffer === undefined) {
          throw new Error('setInputFiles expects file paths or { name, mimeType, buffer } objects');
        }
        return {
          name: f.name,
          mimeType: f.mimeType || guessMimeType(f.name),
          buffer: Buffer.from(f.buffer).toString('base64'),
        };
      });
      if (this.beforeAction) await this.beforeAction();
      const rawTimeout = options?.timeout ?? this.defaultTimeout;
      const timeoutMs = rawTimeout === 0 ? 300_000 : rawTimeout;
      const hooks = this.handlerHooks;
      if (hooks && hooks.hasLocatorHandlers() && !hooks.isRunningLocatorHandler()) {
        await hooks.runLocatorHandlers(Date.now() + timeoutMs, new Set<object>());
      }
      const error = await this.evaluate<string | null, typeof payloads>(
        SET_INPUT_FILES_FN,
        payloads,
        { timeout: rawTimeout }
      );
      if (error) throw new Error(`${this._describe()}.setInputFiles: ${error}`);
      return;
    }
    const arr = (list as string[]).map((f) => {
      if (typeof f !== 'string' || !f.trim()) {
        throw new Error('setInputFiles requires non-empty file path string(s)');
      }
      return path.resolve(f);
    });
    await this.runAction(
      { action: 'set_input_files', files: arr },
      options?.timeout,
      options?.noWaitAfter
    );
  }

  async textContent(options?: TimeoutOption): Promise<string | null> {
    return this.runQuery<string | null>({ query: 'text_content' }, options?.timeout);
  }

  async allTextContents(): Promise<string[]> {
    return this.runEvaluate<string[]>(
      'evaluate_all',
      '(els) => els.map((e) => e.textContent ?? "")',
      undefined,
      0
    );
  }

  async ariaSnapshot(options?: TimeoutOption): Promise<string> {
    return this.runQuery<string>({ query: 'aria_snapshot' }, options?.timeout);
  }

  async innerText(options?: TimeoutOption): Promise<string> {
    return this.runQuery<string>({ query: 'inner_text' }, options?.timeout);
  }

  async allInnerTexts(): Promise<string[]> {
    return this.runEvaluate<string[]>(
      'evaluate_all',
      '(els) => els.map((e) => e.innerText ?? "")',
      undefined,
      0
    );
  }

  async innerHTML(options?: TimeoutOption): Promise<string> {
    return this.runEvaluate<string>(
      'evaluate',
      '(el) => el.innerHTML',
      undefined,
      options?.timeout
    );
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

  async isHidden(options?: TimeoutOption): Promise<boolean> {
    return !(await this.runQuery<boolean>({ query: 'is_visible' }, options?.timeout));
  }

  async isEnabled(options?: TimeoutOption): Promise<boolean> {
    return this.runQuery<boolean>({ query: 'is_enabled' }, options?.timeout);
  }

  async isDisabled(options?: TimeoutOption): Promise<boolean> {
    return !(await this.runQuery<boolean>({ query: 'is_enabled' }, options?.timeout));
  }

  async isEditable(options?: TimeoutOption): Promise<boolean> {
    const res = await this.runQuery<boolean | { __pr_query_error?: string }>(
      { query: 'is_editable' },
      options?.timeout
    );
    if (res && typeof res === 'object' && typeof res.__pr_query_error === 'string') {
      throw new Error(`${this._describe()}.isEditable: ${res.__pr_query_error}`);
    }
    return Boolean(res);
  }

  async isChecked(options?: TimeoutOption): Promise<boolean> {
    return this.runQuery<boolean>({ query: 'is_checked' }, options?.timeout);
  }

  async waitFor(options?: LocatorWaitForOptions): Promise<void> {
    assertSupportedOptions('locator.waitFor', options);
    const state = options?.state ?? 'visible';
    let assertion: Record<string, unknown>;
    switch (state) {
      case 'visible':
        assertion = { assert: 'to_be_visible' };
        break;
      case 'hidden':
        assertion = { assert: 'to_be_hidden' };
        break;
      case 'attached':
        assertion = { assert: 'to_be_attached', attached: true };
        break;
      case 'detached':
        assertion = { assert: 'to_be_attached', attached: false };
        break;
      default:
        throw new Error(
          `locator.waitFor: state must be one of "attached", "detached", "visible", "hidden"; got ${JSON.stringify(state)}`
        );
    }
    let rawTimeout = options?.timeout;
    if (rawTimeout === undefined) {
      if (this.hasExplicitTimeout?.()) {
        rawTimeout = this.defaultTimeout;
      } else {
        const activeInfo = (globalThis as Record<string, unknown>).__playrightActiveTestInfo as
          | { timeout?: number }
          | undefined;
        rawTimeout =
          typeof activeInfo?.timeout === 'number' && activeInfo.timeout > 0
            ? Math.max(this.defaultTimeout, activeInfo.timeout)
            : this.defaultTimeout;
      }
    }
    const timeout = rawTimeout === 0 ? 300_000 : rawTimeout;
    await this.client
      .send(this.sessionId, 'assert_locator', {
        locator: this.chain,
        assertion,
        negate: false,
        timeout_ms: timeout,
      })
      .catch((err) => {
        if (err instanceof PlayRightRpcError && err.code === 'ASSERTION_FAILED') {
          const te = new PlayRightTimeoutError({
            code: err.code,
            message: `locator.waitFor: Timeout ${timeout}ms exceeded waiting for ${this._describe()} to be ${state}`,
            expected: err.expected,
            actual: err.actual,
            snapshot_path: err.snapshotPath,
            near_matches: err.nearMatches,
            retryable: false,
          });
          return this.noteFailure(te);
        }
        return this.noteFailure(err);
      });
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
    assertSupportedOptions('locator.screenshot', options);
    const res = await this.runQuery<{ base64: string }>(
      buildScreenshotQuery(options),
      options?.timeout
    );
    const buf = Buffer.from(res.base64, 'base64');
    if (options?.path) {
      await fs.mkdir(path.dirname(options.path), { recursive: true });
      await fs.writeFile(options.path, buf);
    }
    return buf;
  }

  async dragTo(target: Locator, options?: DragToOptions): Promise<void> {
    assertSupportedOptions('locator.dragTo', options);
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
        trial: !!options?.trial,
        ...(options?.sourcePosition ? { source_position: options.sourcePosition } : {}),
        ...(options?.targetPosition ? { target_position: options.targetPosition } : {}),
      },
      options?.timeout,
      options?.noWaitAfter
    );
  }

  describe(description: string): Locator {
    return new LocatorImpl(
      this.client,
      this.sessionId,
      [...this.chain.steps],
      this.defaultTimeoutProvider,
      this.settleMode,
      this.beforeAction,
      this.onUrlUpdate,
      this.handlerHooks,
      this.handleHost,
      this.ownerPage,
      this.hasExplicitTimeout,
      String(description)
    );
  }

  frameLocator(selector: string): FrameLocator {
    return new FrameLocatorImpl(this.locator(selector) as LocatorImpl);
  }

  contentFrame(): FrameLocator {
    return new FrameLocatorImpl(this);
  }

  toString(): string {
    const q = (s: string) => `'${s.replace(/\\/g, '\\\\').replace(/'/g, "\\'")}'`;
    const fmtSingle = (m: StringMatcherPayload): string =>
      m.match_kind === 'regex' ? `/${m.source}/${m.flags}` : q(m.value);
    const formatSteps = (steps: LocatorStepPayload[]): string =>
      steps
        .map((s) => {
          switch (s.kind) {
            case 'css':
              return `locator(${q(s.selector)})`;
            case 'x_path':
              return `locator(${q('xpath=' + s.expression)})`;
            case 'role':
              return s.name
                ? `getByRole(${q(s.role)}, { name: ${fmtSingle(s.name)} })`
                : `getByRole(${q(s.role)})`;
            case 'text':
              return `getByText(${fmtSingle(s.matcher)})`;
            case 'label':
              return `getByLabel(${fmtSingle(s.matcher)})`;
            case 'placeholder':
              return `getByPlaceholder(${fmtSingle(s.matcher)})`;
            case 'alt_text':
              return `getByAltText(${fmtSingle(s.matcher)})`;
            case 'title':
              return `getByTitle(${fmtSingle(s.matcher)})`;
            case 'test_id':
              return `getByTestId(${fmtSingle(s.matcher)})`;
            case 'filter': {
              const parts: string[] = [];
              if (s.has_text) parts.push(`hasText: ${fmtSingle(s.has_text)}`);
              if (s.has_not_text) parts.push(`hasNotText: ${fmtSingle(s.has_not_text)}`);
              if (s.has) parts.push(`has: ${formatSteps(s.has.steps)}`);
              if (s.has_not) parts.push(`hasNot: ${formatSteps(s.has_not.steps)}`);
              if (s.visible !== undefined) parts.push(`visible: ${s.visible}`);
              return `filter({ ${parts.join(', ')} })`;
            }
            case 'and':
              return `and(${formatSteps(s.other.steps)})`;
            case 'or':
              return `or(${formatSteps(s.other.steps)})`;
            case 'nth':
              return s.index === 0 ? 'first()' : s.index === -1 ? 'last()' : `nth(${s.index})`;
            case 'enter_frame':
              return 'contentFrame()';
          }
        })
        .join('.');
    const base = formatSteps(this.chain.steps);
    return this.customDescription !== undefined
      ? `${base}.describe(${q(this.customDescription)})`
      : base;
  }

  _describe(): string {
    if (this.customDescription !== undefined && this.customDescription.length > 0) {
      return this.customDescription;
    }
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
      this.frameOwner.defaultTimeoutProvider,
      this.frameOwner.settleMode,
      this.frameOwner.beforeAction,
      this.frameOwner.onUrlUpdate,
      this.frameOwner.handlerHooks,
      this.frameOwner.handleHost,
      this.frameOwner.ownerPage,
      this.frameOwner.hasExplicitTimeout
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

// A test timeout names the action or query it interrupted (`locator.click`) and its locator.
// Tracing calls _describe() before entering the API call scope. Wrapping it would recurse.
instrumentApi(LocatorImpl.prototype, 'locator', (l: LocatorImpl) => l._describe(), [
  '_describe',
  'describe',
  'frameLocator',
  'toString',
  'runAction',
  'runQuery',
  'runEvaluate',
]);
