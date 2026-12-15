import type {
  A11yImpact,
  A11yStandard,
  A11yViolation,
  AccessibilityAuditOptions,
  AccessibilityAuditResult,
  Locator,
  Page,
} from '../types.ts';
import { redactUrl } from './redact.ts';

const IMPACT_RANK: Record<A11yImpact, number> = {
  minor: 1,
  moderate: 2,
  serious: 3,
  critical: 4,
};

const STANDARD_LEVELS: Record<A11yStandard, Set<'A' | 'AA' | 'AAA'>> = {
  wcag2a: new Set(['A']),
  wcag2aa: new Set(['A', 'AA']),
  wcag21a: new Set(['A']),
  wcag21aa: new Set(['A', 'AA']),
  wcag21aaa: new Set(['A', 'AA', 'AAA']),
};

interface RawA11yPayload {
  violations: Array<A11yViolation & { level: 'A' | 'AA' | 'AAA' }>;
  checkedNodes: number;
  url: string;
}

/**
 * Run the built-in zero-dependency WCAG 2.1 accessibility audit on a Page or Locator.
 * Works identically on Chromium and macOS WebKit (including open Shadow DOM and strict CSP pages).
 */
export async function runAccessibilityAudit(
  target: Page | Locator,
  options: AccessibilityAuditOptions = {}
): Promise<AccessibilityAuditResult> {
  const standard: A11yStandard = options.standard ?? 'wcag21aa';
  const minImpact: A11yImpact = options.minImpact ?? 'moderate';
  const maxViolations = options.maxViolations ?? 0;
  const disableRules = new Set(options.disableRules ?? []);
  const include = options.include ?? [];
  const exclude = options.exclude ?? [];
  const isPageTarget = typeof (target as Page).goto === 'function';
  const isAAA = standard === 'wcag21aaa';

  const evalFn = (
    firstArg:
      | Element
      | {
          isPage: boolean;
          include: string[];
          exclude: string[];
          disabled: string[];
          isAAA: boolean;
        },
    maybeCfg?: {
      isPage: boolean;
      include: string[];
      exclude: string[];
      disabled: string[];
      isAAA: boolean;
    }
  ): RawA11yPayload => {
    const isElement =
      firstArg !== null &&
      typeof firstArg === 'object' &&
      'nodeType' in firstArg &&
      (firstArg as Element).nodeType === 1;
    const rootEl: Element | null = isElement ? (firstArg as Element) : null;
    const cfg = (isElement ? maybeCfg : firstArg) as {
      isPage: boolean;
      include: string[];
      exclude: string[];
      disabled: string[];
      isAAA: boolean;
    };

    const disabled = new Set(cfg.disabled);
    const violations: Array<A11yViolation & { level: 'A' | 'AA' | 'AAA' }> = [];

    const VALID_ROLES = new Set([
      'alert', 'alertdialog', 'application', 'article', 'banner', 'blockquote', 'button',
      'caption', 'cell', 'checkbox', 'code', 'columnheader', 'combobox', 'command',
      'complementary', 'composite', 'contentinfo', 'definition', 'deletion', 'dialog',
      'directory', 'document', 'emphasis', 'feed', 'figure', 'form', 'generic', 'grid',
      'gridcell', 'group', 'heading', 'img', 'input', 'insertion', 'landmark', 'link',
      'list', 'listbox', 'listitem', 'log', 'main', 'mark', 'marquee', 'math', 'menu',
      'menubar', 'menuitem', 'menuitemcheckbox', 'menuitemradio', 'meter', 'navigation',
      'none', 'note', 'option', 'paragraph', 'presentation', 'progressbar', 'radio',
      'radiogroup', 'range', 'region', 'roletype', 'row', 'rowgroup', 'rowheader',
      'scrollbar', 'search', 'searchbox', 'section', 'sectionhead', 'select', 'separator',
      'slider', 'spinbutton', 'status', 'strong', 'structure', 'subscript', 'superscript',
      'switch', 'tab', 'table', 'tablist', 'tabpanel', 'term', 'textbox', 'time', 'timer',
      'toolbar', 'tooltip', 'tree', 'treegrid', 'treeitem', 'widget', 'window',
    ]);

    const VALID_ARIA_ATTRS = new Set([
      'aria-activedescendant', 'aria-atomic', 'aria-autocomplete', 'aria-braillelabel',
      'aria-brailleroledescription', 'aria-busy', 'aria-checked', 'aria-colcount',
      'aria-colindex', 'aria-colindextext', 'aria-colspan', 'aria-controls', 'aria-current',
      'aria-describedby', 'aria-description', 'aria-details', 'aria-disabled', 'aria-dropeffect',
      'aria-errormessage', 'aria-expanded', 'aria-flowto', 'aria-grabbed', 'aria-haspopup',
      'aria-hidden', 'aria-invalid', 'aria-keyshortcuts', 'aria-label', 'aria-labelledby',
      'aria-level', 'aria-live', 'aria-modal', 'aria-multiline', 'aria-multiselectable',
      'aria-orientation', 'aria-owns', 'aria-placeholder', 'aria-posinset', 'aria-pressed',
      'aria-readonly', 'aria-relevant', 'aria-required', 'aria-roledescription', 'aria-rowcount',
      'aria-rowindex', 'aria-rowindextext', 'aria-rowspan', 'aria-selected', 'aria-setsize',
      'aria-sort', 'aria-valuemax', 'aria-valuemin', 'aria-valuenow', 'aria-valuetext',
    ]);

    const cssEsc = (v: string): string =>
      typeof CSS !== 'undefined' && typeof CSS.escape === 'function'
        ? CSS.escape(v)
        : v.replace(/([^\w-])/g, '\\$1');

    // Cross Shadow DOM boundary cleanly when walking ancestors
    const parentOrHost = (el: Element): Element | null => {
      if (el.parentElement) return el.parentElement;
      const rn = el.getRootNode();
      if (typeof ShadowRoot !== 'undefined' && rn instanceof ShadowRoot) {
        return rn.host;
      }
      return null;
    };

    const scopeRootOf = (el: Element): Document | ShadowRoot => {
      const rn = el.getRootNode();
      if (typeof ShadowRoot !== 'undefined' && rn instanceof ShadowRoot) return rn;
      return document;
    };

    // Memoized style & visibility helpers (avoids O(N * depth) style thrashing)
    const styleCache = new WeakMap<Element, CSSStyleDeclaration>();
    const getStyle = (el: Element): CSSStyleDeclaration => {
      let s = styleCache.get(el);
      if (!s) {
        s = window.getComputedStyle(el);
        styleCache.set(el, s);
      }
      return s;
    };

    const hiddenCache = new WeakMap<Element, boolean>();
    const isHidden = (el: Element): boolean => {
      const cached = hiddenCache.get(el);
      if (cached !== undefined) return cached;
      let result = false;
      if (el.hasAttribute('hidden')) {
        result = true;
      } else {
        const s = getStyle(el);
        if (s.display === 'none' || s.visibility === 'hidden') {
          result = true;
        } else {
          const parent = parentOrHost(el);
          result = parent ? isHidden(parent) : false;
        }
      }
      hiddenCache.set(el, result);
      return result;
    };

    const ariaHiddenCache = new WeakMap<Element, boolean>();
    const isAriaHidden = (el: Element): boolean => {
      const cached = ariaHiddenCache.get(el);
      if (cached !== undefined) return cached;
      let result = el.getAttribute('aria-hidden') === 'true';
      if (!result) {
        const parent = parentOrHost(el);
        result = parent ? isAriaHidden(parent) : false;
      }
      ariaHiddenCache.set(el, result);
      return result;
    };

    const selectorFor = (el: Element): string => {
      if (el.id) return `#${cssEsc(el.id)}`;
      const testId = el.getAttribute('data-testid');
      if (testId) return `[data-testid="${testId.replace(/\\/g, '\\\\').replace(/"/g, '\\"')}"]`;
      const parts: string[] = [];
      let cur: Element | null = el;
      for (let depth = 0; cur && depth < 4 && cur !== document.documentElement; depth++) {
        let seg = cur.tagName.toLowerCase();
        if (cur.id) {
          parts.unshift(`#${cssEsc(cur.id)}`);
          break;
        }
        const cls = (cur.getAttribute('class') ?? '')
          .trim()
          .split(/\s+/)
          .filter(Boolean)
          .slice(0, 2)
          .map(cssEsc);
        if (cls.length) seg += '.' + cls.join('.');
        parts.unshift(seg);
        cur = parentOrHost(cur);
      }
      return parts.join(' > ') || el.tagName.toLowerCase();
    };

    const htmlSnippet = (el: Element): string => {
      const raw = el.outerHTML || `<${el.tagName.toLowerCase()}>`;
      const single = raw.replace(/\s+/g, ' ').trim();
      return single.length > 160 ? single.slice(0, 157) + '...' : single;
    };

    const visibleTextOf = (node: Node): string => {
      if (node.nodeType === Node.TEXT_NODE) {
        return node.textContent ?? '';
      }
      if (node.nodeType !== Node.ELEMENT_NODE) return '';
      const el = node as Element;
      const tag = el.tagName.toLowerCase();
      if (tag === 'script' || tag === 'style' || tag === 'noscript' || tag === 'template') return '';
      if (el.getAttribute('aria-hidden') === 'true' || isHidden(el)) return '';
      if (tag === 'img') return (el.getAttribute('alt') ?? '').trim();
      let out = '';
      for (const child of Array.from(el.childNodes)) {
        out += visibleTextOf(child);
      }
      return out;
    };

    const resolveLabelledBy = (el: Element): string => {
      const ids = (el.getAttribute('aria-labelledby') ?? '').trim().split(/\s+/).filter(Boolean);
      const scope = scopeRootOf(el);
      const texts: string[] = [];
      for (const id of ids) {
        const ref =
          typeof (scope as Document).getElementById === 'function'
            ? (scope as Document).getElementById(id)
            : scope.querySelector(`#${cssEsc(id)}`);
        if (ref) {
          const t = (ref.textContent ?? '').replace(/\s+/g, ' ').trim();
          if (t) texts.push(t);
        }
      }
      return texts.join(' ').trim();
    };

    const accessibleName = (el: Element): string => {
      const ariaLabel = (el.getAttribute('aria-label') ?? '').trim();
      if (ariaLabel) return ariaLabel;
      const labelledBy = resolveLabelledBy(el);
      if (labelledBy) return labelledBy;
      const tag = el.tagName.toLowerCase();
      if (tag === 'input') {
        const type = (el.getAttribute('type') ?? 'text').toLowerCase();
        if (type === 'image') {
          const alt = (el.getAttribute('alt') ?? '').trim();
          if (alt) return alt;
        }
        if (type === 'button' || type === 'submit' || type === 'reset') {
          const val = (el.getAttribute('value') ?? '').trim();
          if (val) return val;
          if (type === 'submit') return 'Submit';
          if (type === 'reset') return 'Reset';
        }
      }
      const visText = visibleTextOf(el).replace(/\s+/g, ' ').trim();
      if (visText) return visText;
      const svgTitle = el.querySelector('svg title');
      if (svgTitle && (svgTitle.textContent ?? '').trim()) return (svgTitle.textContent ?? '').trim();
      const title = (el.getAttribute('title') ?? '').trim();
      if (title) return title;
      return '';
    };

    // Canvas-backed color parser so modern CSS Color 4 (oklch, display-p3, lab, color-mix) works on Chromium & WebKit
    let colorCtx: CanvasRenderingContext2D | null = null;
    try {
      const c = document.createElement('canvas');
      c.width = 1;
      c.height = 1;
      colorCtx = c.getContext('2d', { willReadFrequently: true });
    } catch {
      colorCtx = null;
    }

    const parseRgba = (str: string): [number, number, number, number] | null => {
      const m = str.match(/rgba?\(\s*([\d.]+)[,\s]+([\d.]+)[,\s]+([\d.]+)(?:[,/\s]+([\d.]+))?\s*\)/i);
      if (m) {
        return [
          Number(m[1]),
          Number(m[2]),
          Number(m[3]),
          m[4] !== undefined ? Number(m[4]) : 1,
        ];
      }
      if (!colorCtx || !str || str === 'transparent') return [0, 0, 0, 0];
      try {
        colorCtx.clearRect(0, 0, 1, 1);
        colorCtx.fillStyle = '#000000';
        colorCtx.fillStyle = str;
        colorCtx.fillRect(0, 0, 1, 1);
        const d = colorCtx.getImageData(0, 0, 1, 1).data;
        return [d[0], d[1], d[2], d[3] / 255];
      } catch {
        return null;
      }
    };

    const blendOver = (
      fg: [number, number, number, number],
      bg: [number, number, number]
    ): [number, number, number] => {
      const a = Math.max(0, Math.min(1, fg[3]));
      return [
        fg[0] * a + bg[0] * (1 - a),
        fg[1] * a + bg[1] * (1 - a),
        fg[2] * a + bg[2] * (1 - a),
      ];
    };

    const effectiveOpacity = (el: Element): number => {
      let op = 1;
      let cur: Element | null = el;
      while (cur) {
        const s = getStyle(cur);
        const o = parseFloat(s.opacity);
        if (!Number.isNaN(o)) op *= Math.max(0, Math.min(1, o));
        if (op <= 0) return 0;
        cur = parentOrHost(cur);
      }
      return op;
    };

    // Returns null when an ancestor has a non-none background-image (cannot compute exact contrast reliably)
    const effectiveBackground = (el: Element): [number, number, number] | null => {
      const layers: Array<[number, number, number, number]> = [];
      let cur: Element | null = el;
      while (cur) {
        const s = getStyle(cur);
        if (s.backgroundImage && s.backgroundImage !== 'none') {
          return null;
        }
        const bg = parseRgba(s.backgroundColor);
        if (bg && bg[3] > 0) {
          layers.push(bg);
          if (bg[3] >= 0.999) break;
        }
        cur = parentOrHost(cur);
      }
      let result: [number, number, number] = [255, 255, 255];
      for (let i = layers.length - 1; i >= 0; i--) {
        result = blendOver(layers[i], result);
      }
      return result;
    };

    const relLuminance = ([r, g, b]: [number, number, number]): number => {
      const toLinear = (c: number) => {
        const s = c / 255;
        return s <= 0.04045 ? s / 12.92 : Math.pow((s + 0.055) / 1.055, 2.4);
      };
      return 0.2126 * toLinear(r) + 0.7152 * toLinear(g) + 0.0722 * toLinear(b);
    };

    const contrastRatio = (c1: [number, number, number], c2: [number, number, number]): number => {
      const l1 = relLuminance(c1);
      const l2 = relLuminance(c2);
      const lighter = Math.max(l1, l2);
      const darker = Math.min(l1, l2);
      return (lighter + 0.05) / (darker + 0.05);
    };

    const push = (
      ruleId: string,
      level: 'A' | 'AA' | 'AAA',
      impact: A11yImpact,
      wcag: string,
      message: string,
      el: Element,
      help: string
    ) => {
      if (disabled.has(ruleId)) return;
      violations.push({
        ruleId,
        level,
        impact,
        wcag,
        message,
        selector: selectorFor(el),
        html: htmlSnippet(el),
        help,
      });
    };

    const safeQueryAll = (scope: ParentNode, sel: string, label: string): Element[] => {
      try {
        return Array.from(scope.querySelectorAll(sel));
      } catch {
        throw new Error(`Invalid CSS selector in accessibility audit ${label}: "${sel}"`);
      }
    };

    // Determine roots to scan (also respects include on locator targets)
    let roots: Element[] = [];
    if (rootEl) {
      if (cfg.include.length > 0) {
        for (const sel of cfg.include) {
          roots.push(...safeQueryAll(rootEl, sel, 'include'));
        }
      } else {
        roots = [rootEl];
      }
    } else if (cfg.include.length > 0) {
      for (const sel of cfg.include) {
        roots.push(...safeQueryAll(document, sel, 'include'));
      }
    } else if (document.documentElement) {
      roots = [document.documentElement];
    }

    const excludedSet = new Set<Element>();
    const excludeScope: ParentNode = rootEl ?? document;
    for (const sel of cfg.exclude) {
      for (const el of safeQueryAll(excludeScope, sel, 'exclude')) excludedSet.add(el);
    }
    const isExcluded = (el: Element): boolean => {
      let cur: Element | null = el;
      while (cur) {
        if (excludedSet.has(cur)) return true;
        cur = parentOrHost(cur);
      }
      return false;
    };

    // Document-level rules (only when scanning full page without include scoping)
    if (cfg.isPage && cfg.include.length === 0 && document.documentElement) {
      const lang = (document.documentElement.getAttribute('lang') ?? '').trim();
      if (!lang || !/^[a-zA-Z]{2,3}(?:-[a-zA-Z0-9]{1,8})*$/.test(lang)) {
        push(
          'html-has-lang',
          'A',
          'serious',
          '3.1.1',
          '<html> element must have a valid non-empty lang attribute',
          document.documentElement,
          'Add a valid BCP 47 language tag, e.g. <html lang="en">'
        );
      }

      const titleText = (document.title ?? '').trim();
      if (!titleText) {
        push(
          'document-title',
          'A',
          'serious',
          '2.4.2',
          'Document must have a non-empty <title> element',
          document.head || document.documentElement,
          'Add a descriptive <title> inside <head>'
        );
      }

      const metaViewport = document.querySelector('meta[name="viewport" i]');
      if (metaViewport) {
        const content = (metaViewport.getAttribute('content') ?? '').toLowerCase();
        const noZoom = /user-scalable\s*=\s*(no|0)/i.test(content);
        const maxScaleMatch = content.match(/maximum-scale\s*=\s*([\d.]+)/i);
        const maxScaleTooLow = maxScaleMatch ? parseFloat(maxScaleMatch[1]) < 2 : false;
        if (noZoom || maxScaleTooLow) {
          push(
            'meta-viewport-scalable',
            'AA',
            'critical',
            '1.4.4',
            '<meta name="viewport"> disables pinch-to-zoom',
            metaViewport,
            'Remove user-scalable=no and ensure maximum-scale is >= 2 (or omitted)'
          );
        }
      }
    }

    // Collect all elements including open Shadow DOM
    const allElements: Element[] = [];
    const visit = (node: Element) => {
      if (isExcluded(node)) return;
      allElements.push(node);
      const sr = (node as HTMLElement).shadowRoot;
      if (sr) {
        for (const child of Array.from(sr.children)) visit(child);
      }
      for (const child of Array.from(node.children)) visit(child);
    };
    for (const r of roots) visit(r);

    // Scope activeIds per Document / ShadowRoot (IDs are valid across distinct shadow roots)
    const activeIdsByRoot = new Map<Node, Map<string, Element[]>>();
    let lastHeadingLevel = 0;
    let hasVisibleMainLandmark = false;

    for (const el of allElements) {
      const tag = el.tagName.toLowerCase();
      if (tag === 'script' || tag === 'style' || tag === 'noscript' || tag === 'template') continue;

      const id = el.getAttribute('id');
      if (id) {
        const rn = scopeRootOf(el);
        let rootMap = activeIdsByRoot.get(rn);
        if (!rootMap) {
          rootMap = new Map();
          activeIdsByRoot.set(rn, rootMap);
        }
        const arr = rootMap.get(id) ?? [];
        arr.push(el);
        rootMap.set(id, arr);
      }

      // aria-valid-attr
      for (const attr of Array.from(el.attributes)) {
        if (attr.name.startsWith('aria-') && !VALID_ARIA_ATTRS.has(attr.name)) {
          push(
            'aria-valid-attr',
            'A',
            'critical',
            '4.1.2',
            `Invalid ARIA attribute "${attr.name}"`,
            el,
            'Use a valid WAI-ARIA 1.2 attribute name'
          );
        }
      }

      // aria-valid-role
      const roleAttr = (el.getAttribute('role') ?? '').trim();
      if (roleAttr) {
        const roles = roleAttr.split(/\s+/);
        for (const r of roles) {
          if (!VALID_ROLES.has(r)) {
            push(
              'aria-valid-role',
              'A',
              'critical',
              '4.1.2',
              `Invalid ARIA role "${r}"`,
              el,
              'Use a valid WAI-ARIA 1.2 role value'
            );
          }
        }
      }

      if (isHidden(el)) continue;

      if (tag === 'main' || roleAttr.split(/\s+/).includes('main')) {
        hasVisibleMainLandmark = true;
      }

      // tabindex-positive
      const tabIndexAttr = el.getAttribute('tabindex');
      if (tabIndexAttr !== null) {
        const ti = parseInt(tabIndexAttr, 10);
        if (!Number.isNaN(ti) && ti > 0) {
          push(
            'tabindex-positive',
            'AA',
            'serious',
            '2.4.3',
            `Element has positive tabindex="${ti}"`,
            el,
            'Use tabindex="0" or native DOM order instead of positive tabindex values'
          );
        }
      }

      // aria-hidden-focus
      if (isAriaHidden(el)) {
        const isFocusableTag =
          tag === 'button' ||
          tag === 'input' ||
          tag === 'select' ||
          tag === 'textarea' ||
          (tag === 'a' && el.hasAttribute('href'));
        const isDisabled = el.hasAttribute('disabled');
        const ti = tabIndexAttr !== null ? parseInt(tabIndexAttr, 10) : null;
        if ((!isDisabled && isFocusableTag && ti !== -1) || (ti !== null && ti >= 0)) {
          push(
            'aria-hidden-focus',
            'A',
            'serious',
            '4.1.2',
            'Focusable element is inside an aria-hidden="true" subtree',
            el,
            'Remove aria-hidden="true" or set tabindex="-1" on focusable descendants'
          );
        }
        continue;
      }

      // image-alt (<img> and <input type="image">)
      if (tag === 'img' || (tag === 'input' && (el.getAttribute('type') ?? '').toLowerCase() === 'image')) {
        const isDecorative =
          tag === 'img' &&
          (roleAttr === 'presentation' || roleAttr === 'none' || el.getAttribute('alt') === '');
        const altAttr = el.getAttribute('alt');
        const hasValidAlt = altAttr !== null && altAttr.trim().length > 0;
        const hasAriaName =
          Boolean((el.getAttribute('aria-label') ?? '').trim()) || Boolean(resolveLabelledBy(el));
        if (!isDecorative && !hasValidAlt && !hasAriaName) {
          push(
            'image-alt',
            'A',
            'critical',
            '1.1.1',
            `<${tag}> element is missing a non-empty alt attribute`,
            el,
            'Add a descriptive alt="..." attribute, or alt="" if the image is purely decorative'
          );
        }
      }

      // button-name (<button>, [role="button"], <input type="button|submit|reset">)
      const isInputButton =
        tag === 'input' &&
        ['button', 'submit', 'reset'].includes((el.getAttribute('type') ?? '').toLowerCase());
      if (tag === 'button' || roleAttr === 'button' || isInputButton) {
        if (!accessibleName(el)) {
          push(
            'button-name',
            'A',
            'critical',
            '4.1.2',
            'Button element has no accessible name',
            el,
            'Add visible text, aria-label, or aria-labelledby to the button'
          );
        }
      }

      // link-name
      if ((tag === 'a' && el.hasAttribute('href')) || roleAttr === 'link') {
        if (!accessibleName(el)) {
          push(
            'link-name',
            'A',
            'serious',
            '2.4.4',
            'Link element has no accessible name',
            el,
            'Add descriptive link text, aria-label, or aria-labelledby'
          );
        }
      }

      // label (form controls — checks label has non-empty accessible text & respects ShadowRoot scope)
      if (tag === 'input' || tag === 'select' || tag === 'textarea') {
        const inputType = (el.getAttribute('type') ?? 'text').toLowerCase();
        const skipTypes = new Set(['hidden', 'submit', 'reset', 'button', 'image']);
        if (!(tag === 'input' && skipTypes.has(inputType))) {
          const hasAriaOrTitle =
            Boolean((el.getAttribute('aria-label') ?? '').trim()) ||
            Boolean(resolveLabelledBy(el)) ||
            Boolean((el.getAttribute('title') ?? '').trim());
          const wrappingLabel = el.closest('label');
          const hasWrappingLabel = Boolean(
            wrappingLabel && visibleTextOf(wrappingLabel).replace(/\s+/g, ' ').trim().length > 0
          );
          const scope = scopeRootOf(el);
          const forLabel = id ? scope.querySelector(`label[for="${cssEsc(id)}"]`) : null;
          const hasForLabel = Boolean(
            forLabel && visibleTextOf(forLabel).replace(/\s+/g, ' ').trim().length > 0
          );
          if (!hasAriaOrTitle && !hasWrappingLabel && !hasForLabel) {
            push(
              'label',
              'A',
              'critical',
              '1.3.1',
              `Form control <${tag}> has no associated label`,
              el,
              'Associate a non-empty <label for="...">, wrap in <label>, or add aria-label'
            );
          }
        }
      }

      // frame-title
      if (tag === 'iframe') {
        if (!accessibleName(el)) {
          push(
            'frame-title',
            'A',
            'serious',
            '4.1.2',
            '<iframe> element is missing a title attribute',
            el,
            'Add a concise title="..." attribute describing the iframe content'
          );
        }
      }

      // heading-order (native h1..h6 + [role="heading"][aria-level])
      let headingLevel: number | null = null;
      const hMatch = tag.match(/^h([1-6])$/);
      if (hMatch) {
        headingLevel = parseInt(hMatch[1], 10);
      } else if (roleAttr === 'heading') {
        const ariaLvl = parseInt(el.getAttribute('aria-level') ?? '2', 10);
        if (!Number.isNaN(ariaLvl) && ariaLvl >= 1 && ariaLvl <= 6) headingLevel = ariaLvl;
      }
      if (headingLevel !== null) {
        if (lastHeadingLevel > 0 && headingLevel > lastHeadingLevel + 1) {
          push(
            'heading-order',
            'AA',
            'moderate',
            '1.3.1',
            `Heading level skipped from level ${lastHeadingLevel} to level ${headingLevel}`,
            el,
            `Use heading level ${lastHeadingLevel + 1} to preserve sequential heading hierarchy`
          );
        }
        lastHeadingLevel = headingLevel;
      }

      // color-contrast (only on visible elements with direct non-empty text nodes and opaque/non-image bg)
      if (!disabled.has('color-contrast')) {
        let hasDirectText = false;
        for (const child of Array.from(el.childNodes)) {
          if (child.nodeType === Node.TEXT_NODE && (child.textContent ?? '').trim().length > 0) {
            hasDirectText = true;
            break;
          }
        }
        if (hasDirectText) {
          const rect = el.getBoundingClientRect();
          const op = effectiveOpacity(el);
          if (rect.width > 0 && rect.height > 0 && op > 0) {
            const style = getStyle(el);
            const fgRgba = parseRgba(style.color);
            const bgRgb = effectiveBackground(el);
            if (fgRgba && fgRgba[3] > 0 && bgRgb) {
              const fgWithOp: [number, number, number, number] = [
                fgRgba[0],
                fgRgba[1],
                fgRgba[2],
                fgRgba[3] * op,
              ];
              const fgRgb = blendOver(fgWithOp, bgRgb);
              const ratio = contrastRatio(fgRgb, bgRgb);
              const fontSize = parseFloat(style.fontSize) || 16;
              const rawWeight = style.fontWeight;
              const fontWeight =
                rawWeight === 'bold' || rawWeight === 'bolder'
                  ? 700
                  : parseInt(rawWeight, 10) || 400;
              const isLargeText = fontSize >= 24 || (fontSize >= 18.66 && fontWeight >= 700);
              const required = cfg.isAAA
                ? isLargeText
                  ? 4.5
                  : 7.0
                : isLargeText
                  ? 3.0
                  : 4.5;
              if (ratio < required) {
                push(
                  'color-contrast',
                  cfg.isAAA ? 'AAA' : 'AA',
                  'serious',
                  cfg.isAAA ? '1.4.6' : '1.4.3',
                  `Insufficient color contrast ${ratio.toFixed(2)}:1 (requires >= ${required.toFixed(1)}:1)`,
                  el,
                  'Increase foreground/background luminance contrast to meet WCAG threshold'
                );
              }
            }
          }
        }
      }
    }

    // landmark-one-main (checked against collected visible elements, including Shadow DOM)
    if (cfg.isPage && cfg.include.length === 0 && document.body && !hasVisibleMainLandmark) {
      push(
        'landmark-one-main',
        'AA',
        'moderate',
        '1.3.1',
        'Document does not contain a visible <main> or [role="main"] landmark',
        document.body,
        'Wrap primary page content in a visible <main> element'
      );
    }

    // duplicate-id-active (scoped per Document / ShadowRoot)
    for (const [rn, rootMap] of activeIdsByRoot.entries()) {
      const scope = rn as Document | ShadowRoot;
      for (const [idVal, els] of rootMap.entries()) {
        if (els.length > 1) {
          const esc = cssEsc(idVal);
          const hasInteractive = els.some((e) => {
            const t = e.tagName.toLowerCase();
            return (
              t === 'button' ||
              t === 'input' ||
              t === 'select' ||
              t === 'textarea' ||
              t === 'a' ||
              e.hasAttribute('tabindex') ||
              Boolean(
                scope.querySelector(
                  `[aria-labelledby~="${esc}"], [aria-describedby~="${esc}"], label[for="${esc}"]`
                )
              )
            );
          });
          if (hasInteractive) {
            push(
              'duplicate-id-active',
              'A',
              'serious',
              '4.1.1',
              `Duplicate active id="${idVal}" found (${els.length} elements in same root)`,
              els[1],
              'Ensure interactive and ARIA-referenced id attributes are unique within their root'
            );
          }
        }
      }
    }

    return {
      violations,
      checkedNodes: allElements.length,
      url: window.location.href,
    };
  };

  const evalCfg = {
    isPage: isPageTarget,
    include,
    exclude,
    disabled: Array.from(disableRules),
    isAAA,
  };

  let raw: RawA11yPayload;
  if (isPageTarget) {
    raw = await (target as Page).evaluate(
      evalFn as unknown as (arg: typeof evalCfg) => RawA11yPayload,
      evalCfg
    );
  } else {
    raw = await (target as Locator).evaluate(
      evalFn as unknown as (el: Element, arg: typeof evalCfg) => RawA11yPayload,
      evalCfg
    );
  }

  const allowedLevels = STANDARD_LEVELS[standard];
  const minRank = IMPACT_RANK[minImpact];
  const filtered: A11yViolation[] = raw.violations
    .filter((v) => allowedLevels.has(v.level) && IMPACT_RANK[v.impact] >= minRank)
    .map(({ level: _level, ...rest }) => rest);

  return {
    passed: filtered.length <= maxViolations,
    standard,
    checkedNodes: raw.checkedNodes,
    url: redactUrl(raw.url),
    violations: filtered,
  };
}

export function formatAccessibilityFailure(result: AccessibilityAuditResult, maxViolations = 0): string {
  const lines = [
    `Accessibility audit (${result.standard}) failed with ${result.violations.length} violation(s) (max allowed: ${maxViolations}) on ${result.url}:`,
  ];
  for (const v of result.violations.slice(0, 15)) {
    lines.push(`  [${v.impact.toUpperCase()}] ${v.ruleId} (WCAG ${v.wcag}) — ${v.message}`);
    lines.push(`    Selector: ${v.selector}`);
    lines.push(`    Element:  ${v.html}`);
    lines.push(`    Fix:      ${v.help}`);
  }
  if (result.violations.length > 15) {
    lines.push(`  ... and ${result.violations.length - 15} more violation(s)`);
  }
  return lines.join('\n');
}
