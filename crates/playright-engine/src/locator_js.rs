use crate::LocatorMode;
use playright_protocol::{
    LocatorAssertionKind, LocatorChain, LocatorQueryKind, PageAssertionKind,
};
use serde_json::json;

/// Shared locator runtime engine evaluated inside the `"playright"` isolated world.
macro_rules! locator_runtime_core_js {
    () => {
        r#"
function __prNormWs(s) {
  return String(s ?? '').replace(/\s+/g, ' ').trim();
}

// `ignoreCase` folds case for string matchers only. `regexIgnoreCase` is the assertions'
// explicit `ignoreCase: true`, which Playwright applies to a regex as the `i` flag.
function __prMatches(actual, matcher, defaultExact, ignoreCase = false, regexIgnoreCase = false) {
  if (!matcher) return true;
  const text = String(actual ?? '');
  if (matcher.match_kind === 'exact') {
    const a = __prNormWs(text);
    const b = __prNormWs(matcher.value);
    return ignoreCase ? a.toLowerCase() === b.toLowerCase() : a === b;
  }
  if (matcher.match_kind === 'substring') {
    const a = __prNormWs(text);
    const b = __prNormWs(matcher.value);
    if (defaultExact) {
      return ignoreCase ? a.toLowerCase() === b.toLowerCase() : a === b;
    }
    return ignoreCase ? a.toLowerCase().includes(b.toLowerCase()) : a.includes(b);
  }
  if (matcher.match_kind === 'regex') {
    // A regex keeps the author's flags, as in Playwright: `ignoreCase` is for strings only.
    let flags = (matcher.flags || '').replace(/g/g, '');
    if (regexIgnoreCase && !flags.includes('i')) flags += 'i';
    return new RegExp(matcher.source, flags).test(text);
  }
  return false;
}

function __prAllElements(root, includeRoot = false) {
  const out = [];
  const start = root || document.documentElement;
  if (!start) return out;
  const walk = (node) => {
    if (node.nodeType === 1) {
      out.push(node);
      if (node.shadowRoot) {
        for (const c of node.shadowRoot.children) walk(c);
      }
      for (const c of node.children) walk(c);
    }
  };
  if (includeRoot) {
    walk(start);
  } else {
    if (start.shadowRoot) {
      for (const c of start.shadowRoot.children) walk(c);
    }
    for (const c of start.children) walk(c);
  }
  return out;
}

function __prTopViewportRect(el) {
  const r = el.getBoundingClientRect();
  let left = r.left;
  let top = r.top;
  let width = r.width;
  let height = r.height;
  let visL = left;
  let visT = top;
  let visR = left + width;
  let visB = top + height;
  let doc = el.ownerDocument;
  while (doc && doc.defaultView && doc.defaultView.frameElement) {
    const frEl = doc.defaultView.frameElement;
    const fr = frEl.getBoundingClientRect();
    const parentWin = frEl.ownerDocument?.defaultView || window;
    const cs = parentWin.getComputedStyle(frEl);
    const sx = frEl.offsetWidth > 0 ? fr.width / frEl.offsetWidth : 1;
    const sy = frEl.offsetHeight > 0 ? fr.height / frEl.offsetHeight : 1;
    const ox = fr.left + ((parseFloat(cs.borderLeftWidth) || 0) + (parseFloat(cs.paddingLeft) || 0)) * sx;
    const oy = fr.top + ((parseFloat(cs.borderTopWidth) || 0) + (parseFloat(cs.paddingTop) || 0)) * sy;
    left = ox + left * sx;
    top = oy + top * sy;
    width *= sx;
    height *= sy;
    visL = Math.max(ox + visL * sx, ox);
    visT = Math.max(oy + visT * sy, oy);
    visR = Math.min(ox + visR * sx, ox + frEl.clientWidth * sx);
    visB = Math.min(oy + visB * sy, oy + frEl.clientHeight * sy);
    doc = frEl.ownerDocument;
  }
  return { left, top, width, height, visL, visT, visR, visB };
}

function __prDeepElementFromPoint(x, y, startRoot = document) {
  let root = startRoot;
  let curX = x;
  let curY = y;
  for (let depth = 0; depth < 16; depth++) {
    let hit = root && root.elementFromPoint ? root.elementFromPoint(curX, curY) : null;
    if (!hit) return null;
    while (hit && hit.shadowRoot && hit.shadowRoot.elementFromPoint) {
      const inner = hit.shadowRoot.elementFromPoint(curX, curY);
      if (!inner || inner === hit) break;
      hit = inner;
    }
    if ((hit.tagName === 'IFRAME' || hit.tagName === 'FRAME') && hit.contentDocument) {
      const fr = hit.getBoundingClientRect();
      const pWin = hit.ownerDocument?.defaultView || window;
      const cs = pWin.getComputedStyle(hit);
      const sx = hit.offsetWidth > 0 ? fr.width / hit.offsetWidth : 1;
      const sy = hit.offsetHeight > 0 ? fr.height / hit.offsetHeight : 1;
      curX = (curX - fr.left) / sx - ((parseFloat(cs.borderLeftWidth) || 0) + (parseFloat(cs.paddingLeft) || 0));
      curY = (curY - fr.top) / sy - ((parseFloat(cs.borderTopWidth) || 0) + (parseFloat(cs.paddingTop) || 0));
      root = hit.contentDocument;
      continue;
    }
    return hit;
  }
  return null;
}

function __prComposedContains(ancestor, desc) {
  let cur = desc;
  while (cur) {
    if (cur === ancestor) return true;
    if (cur.assignedSlot) {
      cur = cur.assignedSlot;
      continue;
    }
    cur = cur.parentNode || cur.host || null;
  }
  return false;
}

function __prDeepActiveElement(startDoc = document) {
  let active = startDoc?.activeElement || null;
  for (let depth = 0; depth < 16 && active; depth++) {
    if (active.shadowRoot && active.shadowRoot.activeElement) {
      active = active.shadowRoot.activeElement;
      continue;
    }
    if ((active.tagName === 'IFRAME' || active.tagName === 'FRAME') && active.contentDocument?.activeElement) {
      active = active.contentDocument.activeElement;
      continue;
    }
    break;
  }
  return active;
}

function __prFindLabelTextFor(el) {
  if (!el.id) return '';
  const esc = CSS.escape(el.id);
  const rootNode = el.getRootNode();
  if (rootNode && rootNode.querySelector) {
    const localLbl = rootNode.querySelector(`label[for="${esc}"]`);
    if (localLbl && localLbl.innerText.trim()) return localLbl.innerText;
  }
  const ownerDoc = el.ownerDocument || document;
  const docLbl = ownerDoc.querySelector(`label[for="${esc}"]`);
  return docLbl ? (docLbl.innerText || '') : '';
}

// ---- ARIA primitives: roles, hidden-ness, accessible names. ----
// Ported from Playwright 1.65 `packages/injected/src/roleUtils.ts` and `domUtils.ts`
// (Copyright Microsoft Corporation, Apache License 2.0), so that `getByRole`, aria snapshots and
// visibility checks see a page the way Playwright does.
//
// Per-pass memo (styles, hidden-ness, roles, names): `__prWithCache` sets it around one
// evaluation so the DOM is read once per element, and drops it afterwards so a retry sees
// fresh state.
let __prCache = null;
function __prWithCache(fn) {
  if (__prCache) return fn();
  __prCache = {
    style: new Map(), before: new Map(), after: new Map(), styleVisible: new Map(), hidden: new Map(),
    role: new Map(), name: new Map(), nameHidden: new Map(), disabled: new Map(),
    cssBefore: new Map(), cssAfter: new Map(), cssOwn: new Map(),
  };
  try { return fn(); } finally { __prCache = null; }
}

function __prTag(el) {
  const t = el.tagName;
  if (typeof t === 'string') {
    const c = t.charCodeAt(0);
    return c >= 97 && c <= 122 ? t.toUpperCase() : t;
  }
  if (typeof HTMLFormElement !== 'undefined' && el instanceof HTMLFormElement) return 'FORM';
  return String(el.tagName).toUpperCase();
}

function __prStyle(el, pseudo) {
  const memo = __prCache ? (pseudo === '::before' ? __prCache.before : pseudo === '::after' ? __prCache.after : __prCache.style) : null;
  if (memo && memo.has(el)) return memo.get(el);
  let st = null;
  try { st = (el.ownerDocument?.defaultView || window).getComputedStyle(el, pseudo || null); } catch (_) {}
  if (memo) memo.set(el, st);
  return st;
}

function __prParentOrHost(el) {
  if (el.parentElement) return el.parentElement;
  if (!el.parentNode) return null;
  if (el.parentNode.nodeType === 11 && el.parentNode.host) return el.parentNode.host;
  return null;
}

function __prClosestCross(el, sel) {
  while (el) {
    const hit = el.closest(sel);
    if (hit) return hit;
    const root = el.getRootNode();
    el = root && root.host ? root.host : null;
  }
  return null;
}

// Own style visible: `visibility`, plus what `checkVisibility()` sees up the flat tree
// (`display: none`, closed `<details>`, `content-visibility`). Opacity does not count.
function __prStyleVisible(el, style) {
  const memo = __prCache ? __prCache.styleVisible : null;
  if (memo && memo.has(el)) return memo.get(el);
  style = style || __prStyle(el);
  let ok = true;
  if (style) {
    if (typeof el.checkVisibility === 'function') {
      // WebKit reports options of a listbox `<select>` as not visible.
      const sel = __prTag(el) === 'OPTION' ? el.closest('select') : null;
      const webkitOption = !!sel && __prIsWebKit() && (sel.multiple || sel.size > 1) && style.display !== 'none';
      if (!el.checkVisibility() && !webkitOption) ok = false;
    } else {
      const det = el.closest('details,summary');
      if (det !== el && det && __prTag(det) === 'DETAILS' && !det.open) ok = false;
    }
    if (ok && style.visibility !== 'visible') ok = false;
  }
  if (memo) memo.set(el, ok);
  return ok;
}

function __prIsWebKit() {
  const ua = navigator.userAgent || '';
  return ua.includes('AppleWebKit') && !ua.includes('Chrome') && !ua.includes('Chromium');
}

// One Range per document, as in Playwright: every live Range slows down DOM mutation.
const __prRanges = new WeakMap();
function __prVisibleTextNode(node) {
  try {
    const doc = node.ownerDocument;
    let range = __prRanges.get(doc);
    if (!range) { range = doc.createRange(); __prRanges.set(doc, range); }
    range.selectNode(node);
    const r = range.getBoundingClientRect();
    return r.width > 0 && r.height > 0;
  } catch (_) { return false; }
}

function __prBox(el) {
  const style = __prStyle(el);
  if (!style) return { visible: true, inline: false };
  if (style.display === 'contents') {
    for (let c = el.firstChild; c; c = c.nextSibling) {
      if (c.nodeType === 1 && __prIsVisible(c)) return { visible: true, inline: false };
      if (c.nodeType === 3 && __prVisibleTextNode(c)) return { visible: true, inline: true };
    }
    return { visible: false, inline: false };
  }
  if (!__prStyleVisible(el, style)) return { visible: false, inline: false };
  const r = el.getBoundingClientRect();
  return { visible: r.width > 0 && r.height > 0, inline: style.display === 'inline' };
}

// Playwright's rule: a non-empty box and a visible style; `opacity: 0` is still visible.
// The frame chain must be displayed too.
function __prIsVisible(el) {
  if (!el || !el.isConnected) return false;
  if (!__prBox(el).visible) return false;
  let doc = el.ownerDocument;
  while (doc && doc.defaultView && doc.defaultView.frameElement) {
    const frEl = doc.defaultView.frameElement;
    if (!__prBox(frEl).visible) return false;
    doc = frEl.ownerDocument;
  }
  return true;
}

function __prAriaBool(v) {
  return v === null || v === undefined ? undefined : String(v).toLowerCase() === 'true';
}

function __prIgnoredForAria(el) {
  const t = __prTag(el);
  return t === 'STYLE' || t === 'SCRIPT' || t === 'NOSCRIPT' || t === 'TEMPLATE';
}

// Outside the accessibility tree: `display: none` / `aria-hidden="true"` on itself or an
// ancestor, its own style not visible, or light DOM a shadow root leaves unslotted.
function __prIsHiddenForAria(el) {
  if (__prIgnoredForAria(el)) return true;
  const style = __prStyle(el);
  const isSlot = el.nodeName === 'SLOT';
  if (style && style.display === 'contents' && !isSlot) {
    for (let c = el.firstChild; c; c = c.nextSibling) {
      if (c.nodeType === 1 && !__prIsHiddenForAria(c)) return false;
      if (c.nodeType === 3 && __prVisibleTextNode(c)) return false;
    }
    return true;
  }
  const optionInSelect = el.nodeName === 'OPTION' && !!el.closest('select');
  if (!optionInSelect && !isSlot && !__prStyleVisible(el, style)) return true;
  return __prBelongsToHidden(el);
}

function __prBelongsToHidden(el) {
  const memo = __prCache ? __prCache.hidden : null;
  if (memo && memo.has(el)) return memo.get(el);
  let hidden = false;
  if (el.parentElement && el.parentElement.shadowRoot && !el.assignedSlot) hidden = true;
  if (!hidden) {
    const st = __prStyle(el);
    hidden = !st || st.display === 'none' || __prAriaBool(el.getAttribute('aria-hidden')) === true;
  }
  if (!hidden) {
    const parent = __prParentOrHost(el);
    if (parent) hidden = __prBelongsToHidden(parent);
  }
  if (memo) memo.set(el, hidden);
  return hidden;
}

function __prTextNodeNotRendered(text) {
  const parent = text.parentElement;
  if (!parent) return false;
  if (parent.shadowRoot && !text.assignedSlot) return true;
  if (__prTag(parent) === 'DETAILS' && !parent.open) return true;
  return false;
}

const __prValidRoles = ['alert', 'alertdialog', 'application', 'article', 'banner', 'blockquote',
  'button', 'caption', 'cell', 'checkbox', 'code', 'columnheader', 'combobox', 'complementary',
  'contentinfo', 'definition', 'deletion', 'dialog', 'directory', 'document', 'emphasis', 'feed',
  'figure', 'form', 'generic', 'grid', 'gridcell', 'group', 'heading', 'img', 'insertion', 'link',
  'list', 'listbox', 'listitem', 'log', 'main', 'mark', 'marquee', 'math', 'meter', 'menu', 'menubar',
  'menuitem', 'menuitemcheckbox', 'menuitemradio', 'navigation', 'none', 'note', 'option', 'paragraph',
  'presentation', 'progressbar', 'radio', 'radiogroup', 'region', 'row', 'rowgroup', 'rowheader',
  'scrollbar', 'search', 'searchbox', 'separator', 'slider', 'spinbutton', 'status', 'strong',
  'subscript', 'superscript', 'switch', 'tab', 'table', 'tablist', 'tabpanel', 'term', 'textbox',
  'time', 'timer', 'toolbar', 'tooltip', 'tree', 'treegrid', 'treeitem'];

const __prNoNamingRoles = ['caption', 'code', 'deletion', 'emphasis', 'generic', 'insertion',
  'paragraph', 'presentation', 'strong', 'subscript', 'superscript'];
const __prGlobalAria = [
  ['aria-atomic'], ['aria-busy'], ['aria-controls'], ['aria-current'], ['aria-describedby'],
  ['aria-details'], ['aria-dropeffect'], ['aria-flowto'], ['aria-grabbed'], ['aria-hidden'],
  ['aria-keyshortcuts'], ['aria-label', __prNoNamingRoles], ['aria-labelledby', __prNoNamingRoles],
  ['aria-live'], ['aria-owns'], ['aria-relevant'], ['aria-roledescription', ['generic']],
];

function __prHasGlobalAria(el, forRole) {
  return __prGlobalAria.some(([attr, prohibited]) => !(prohibited || []).includes(forRole || '') && el.hasAttribute(attr));
}

function __prHasTabIndex(el) {
  return !Number.isNaN(Number(String(el.getAttribute('tabindex'))));
}

function __prNativelyFocusable(el) {
  const t = __prTag(el);
  if (['BUTTON', 'DETAILS', 'SELECT', 'TEXTAREA'].includes(t)) return true;
  if (t === 'A' || t === 'AREA') return el.hasAttribute('href');
  if (t === 'INPUT') return !el.hidden;
  return false;
}

function __prIsFocusable(el) {
  return !__prNativelyDisabled(el) && (__prNativelyFocusable(el) || __prHasTabIndex(el));
}

function __prHasExplicitName(el) {
  return el.hasAttribute('aria-label') || el.hasAttribute('aria-labelledby');
}

const __prNoLandmarkAncestor = 'article:not([role]), aside:not([role]), main:not([role]), nav:not([role]), section:not([role]), [role=article], [role=complementary], [role=main], [role=navigation], [role=region]';

function __prIdRefs(el, ref) {
  if (!ref) return [];
  const root = el.getRootNode();
  if (!root || !root.querySelector) return [];
  try {
    const out = [];
    for (const id of ref.split(/[ \t\n\f\r]+/).filter(Boolean)) {
      const hit = root.querySelector('#' + CSS.escape(id));
      if (hit && !out.includes(hit)) out.push(hit);
    }
    return out;
  } catch (_) { return []; }
}

function __prExplicitRole(el) {
  const roles = (el.getAttribute('role') || '').toLowerCase().split(' ').map(r => r.trim());
  return roles.find(r => __prValidRoles.includes(r)) || null;
}

function __prIsHeaderCell(el) { return !!el && __prTag(el) === 'TH'; }
function __prIsNonEmptyDataCell(el) {
  if (!el || __prTag(el) !== 'TD') return false;
  return !!((el.textContent || '').trim() || el.children.length > 0);
}

function __prImplicitRoleByTag(el) {
  switch (__prTag(el)) {
    case 'A': case 'AREA': return el.hasAttribute('href') ? 'link' : null;
    case 'ARTICLE': return 'article';
    case 'ASIDE': return 'complementary';
    case 'BLOCKQUOTE': return 'blockquote';
    case 'BUTTON': return 'button';
    case 'CAPTION': return 'caption';
    case 'CODE': return 'code';
    case 'DATALIST': return 'listbox';
    case 'DD': return 'definition';
    case 'DEL': return 'deletion';
    case 'DETAILS': return 'group';
    case 'DFN': case 'DT': return 'term';
    case 'DIALOG': return 'dialog';
    case 'EM': return 'emphasis';
    case 'FIELDSET': return 'group';
    case 'FIGURE': return 'figure';
    case 'FOOTER': return __prClosestCross(el, __prNoLandmarkAncestor) ? null : 'contentinfo';
    case 'FORM': return __prHasExplicitName(el) ? 'form' : null;
    case 'H1': case 'H2': case 'H3': case 'H4': case 'H5': case 'H6': return 'heading';
    case 'HEADER': return __prClosestCross(el, __prNoLandmarkAncestor) ? null : 'banner';
    case 'HR': return 'separator';
    case 'HTML': return 'document';
    case 'IMG':
      return el.getAttribute('alt') === '' && !el.getAttribute('title') && !__prHasGlobalAria(el) && !__prHasTabIndex(el)
        ? 'presentation' : 'img';
    case 'INPUT': {
      const type = String(el.type || '').toLowerCase();
      if (['email', 'search', 'tel', 'text', 'url', ''].includes(type)) {
        const list = __prIdRefs(el, el.getAttribute('list'))[0];
        if (list && __prTag(list) === 'DATALIST') return 'combobox';
        return type === 'search' ? 'searchbox' : 'textbox';
      }
      if (type === 'hidden') return null;
      if (type === 'file') return 'button';
      return { button: 'button', checkbox: 'checkbox', image: 'button', number: 'spinbutton', radio: 'radio',
        range: 'slider', reset: 'button', submit: 'button' }[type] || 'textbox';
    }
    case 'INS': return 'insertion';
    case 'LI': return 'listitem';
    case 'MAIN': return 'main';
    case 'MARK': return 'mark';
    case 'MATH': return 'math';
    case 'MENU': case 'OL': case 'UL': return 'list';
    case 'METER': return 'meter';
    case 'NAV': return 'navigation';
    case 'OPTGROUP': return 'group';
    case 'OPTION': return 'option';
    case 'OUTPUT': return 'status';
    case 'P': return 'paragraph';
    case 'PROGRESS': return 'progressbar';
    case 'SEARCH': return 'search';
    case 'SECTION': return __prHasExplicitName(el) ? 'region' : null;
    case 'SELECT': return el.hasAttribute('multiple') || el.size > 1 ? 'listbox' : 'combobox';
    case 'STRONG': return 'strong';
    case 'SUB': return 'subscript';
    case 'SUP': return 'superscript';
    case 'SVG': return 'img';
    case 'TABLE': return 'table';
    case 'TBODY': case 'TFOOT': case 'THEAD': return 'rowgroup';
    case 'TD': {
      const table = __prClosestCross(el, 'table');
      const role = table ? __prExplicitRole(table) : '';
      return role === 'grid' || role === 'treegrid' ? 'gridcell' : 'cell';
    }
    case 'TEXTAREA': return 'textbox';
    case 'TH': {
      const scope = el.getAttribute('scope');
      if (scope === 'col' || scope === 'colgroup') return 'columnheader';
      if (scope === 'row' || scope === 'rowgroup') return 'rowheader';
      const next = el.nextElementSibling;
      const prev = el.previousElementSibling;
      const row = el.parentElement && __prTag(el.parentElement) === 'TR' ? el.parentElement : null;
      if (!next && !prev) {
        if (row) {
          const table = __prClosestCross(row, 'table');
          if (table && table.rows.length <= 1) return null;
        }
        return 'columnheader';
      }
      if (__prIsHeaderCell(next) && __prIsHeaderCell(prev)) return 'columnheader';
      if (__prIsNonEmptyDataCell(next) || __prIsNonEmptyDataCell(prev)) return 'rowheader';
      return 'columnheader';
    }
    case 'TIME': return 'time';
    case 'TR': return 'row';
  }
  return null;
}

const __prPresentationParents = {
  DD: ['DL', 'DIV'], DIV: ['DL'], DT: ['DL', 'DIV'], LI: ['OL', 'UL'], TBODY: ['TABLE'], TD: ['TR'],
  TFOOT: ['TABLE'], TH: ['TR'], THEAD: ['TABLE'], TR: ['THEAD', 'TBODY', 'TFOOT', 'TABLE'],
};

function __prImplicitRole(el) {
  const implicit = __prImplicitRoleByTag(el) || '';
  if (!implicit) return null;
  let anc = el;
  while (anc) {
    const parent = __prParentOrHost(anc);
    const parents = __prPresentationParents[__prTag(anc)];
    if (!parents || !parent || !parents.includes(__prTag(parent))) break;
    const pr = __prExplicitRole(parent);
    if ((pr === 'none' || pr === 'presentation') && !__prPresentationConflict(parent, pr)) return pr;
    anc = parent;
  }
  return implicit;
}

function __prPresentationConflict(el, role) {
  return __prHasGlobalAria(el, role) || __prIsFocusable(el);
}

// ARIA role of an element, '' when it has none.
function __prGetRole(el) {
  const memo = __prCache ? __prCache.role : null;
  if (memo && memo.has(el)) return memo.get(el);
  let role;
  const explicit = __prExplicitRole(el);
  if (!explicit) {
    role = __prImplicitRole(el);
  } else if (explicit === 'none' || explicit === 'presentation') {
    const implicit = __prImplicitRole(el);
    role = __prPresentationConflict(el, implicit) ? implicit : explicit;
  } else {
    role = explicit;
  }
  role = role || '';
  if (memo) memo.set(el, role);
  return role;
}

function __prTrimFlat(s) { return String(s || '').trim(); }
// Whitespace collapsed, non-breaking spaces kept, as in Playwright's `asFlatString`.
function __prFlat(s) {
  return String(s || '').split('\u00a0').map(c => c.replace(/\r\n/g, '\n').replace(/[\u200b\u00ad]/g, '').replace(/\s\s*/g, ' ')).join('\u00a0').trim();
}

// Value of the CSS `content` property as text: strings, `attr()`, and the alternative text
// after `/`. Anything else (counters, images without alt) yields no text.
function __prParseCssContent(el, content, isPseudo) {
  if (!content || content === 'none' || content === 'normal') return undefined;
  const tokens = [];
  let i = 0;
  while (i < content.length) {
    const ch = content[i];
    if (/\s/.test(ch)) { i++; continue; }
    if (ch === '"' || ch === "'") {
      let s = '';
      i++;
      while (i < content.length && content[i] !== ch) {
        if (content[i] === '\\' && i + 1 < content.length) {
          const hex = /^[0-9a-fA-F]{1,6}/.exec(content.slice(i + 1));
          if (hex) {
            s += String.fromCodePoint(parseInt(hex[0], 16));
            i += 1 + hex[0].length;
            if (content[i] === ' ') i++;
            continue;
          }
          if (content[i + 1] === '\n') { i += 2; continue; }
          s += content[i + 1];
          i += 2;
          continue;
        }
        s += content[i++];
      }
      i++;
      tokens.push({ kind: 'string', value: s });
      continue;
    }
    if (ch === '/') { tokens.push({ kind: 'delim' }); i++; continue; }
    const m = /^attr\(\s*([-\w]+)\s*\)/i.exec(content.slice(i));
    if (m) { tokens.push({ kind: 'attr', value: m[1] }); i += m[0].length; continue; }
    // Any other token (url(), counter(), identifiers): skip to the next whitespace or slash.
    let depth = 0;
    while (i < content.length && (depth > 0 || (!/\s/.test(content[i]) && content[i] !== '/'))) {
      if (content[i] === '(') depth++;
      if (content[i] === ')') depth--;
      i++;
    }
    tokens.push({ kind: 'other' });
  }
  let list = tokens;
  const delim = list.findIndex(t => t.kind === 'delim');
  if (delim !== -1) list = list.slice(delim + 1);
  else if (!isPseudo) return undefined;
  const out = [];
  for (const t of list) {
    if (t.kind === 'string') out.push(t.value);
    else if (t.kind === 'attr') out.push(el.getAttribute(t.value) || '');
    else return undefined;
  }
  return out.join('');
}

function __prCssContent(el, pseudo) {
  const memo = __prCache ? (pseudo === '::before' ? __prCache.cssBefore : pseudo === '::after' ? __prCache.cssAfter : __prCache.cssOwn) : null;
  if (memo && memo.has(el)) return memo.get(el);
  const st = __prStyle(el, pseudo);
  let content;
  if (st) {
    const value = st.content;
    if (value && value !== 'none' && value !== 'normal' && st.display !== 'none' && st.visibility !== 'hidden') {
      content = __prParseCssContent(el, value, !!pseudo);
    }
  }
  // Non-inline pseudo-elements are set apart by spaces; inline ones are glued to the text.
  if (pseudo && content !== undefined && (st?.display || 'inline') !== 'inline') content = ' ' + content + ' ';
  if (memo) memo.set(el, content);
  return content;
}

function __prLabelledByElements(el) {
  const refs = el.ariaLabelledByElements || __prIdRefs(el, el.getAttribute('aria-labelledby'));
  return refs && refs.length ? [...refs] : null;
}

function __prAllowsNameFromContent(role, descendant) {
  return ['button', 'cell', 'checkbox', 'columnheader', 'gridcell', 'heading', 'link', 'menuitem',
    'menuitemcheckbox', 'menuitemradio', 'option', 'radio', 'row', 'rowheader', 'switch', 'tab',
    'tooltip', 'treeitem'].includes(role)
    || (descendant && ['', 'caption', 'code', 'contentinfo', 'definition', 'deletion', 'emphasis',
      'insertion', 'list', 'listitem', 'mark', 'none', 'paragraph', 'presentation', 'region', 'row',
      'rowgroup', 'section', 'strong', 'subscript', 'superscript', 'table', 'term', 'time'].includes(role));
}

function __prInHiddenRef(o) {
  return !!(o.inLabelledBy?.hidden || o.inDescribedBy?.hidden || o.inNative?.hidden || o.inLabel?.hidden);
}

function __prNameFromLabels(labels, o) {
  return [...labels].map(label => __prTextAlt(label, {
    ...o,
    inLabel: { hidden: __prIsHiddenForAria(label) },
    inNative: undefined, inLabelledBy: undefined, inDescribedBy: undefined, target: undefined,
  })).filter(Boolean).join(' ');
}

function __prQueryInOwned(el, sel) {
  const out = [...el.querySelectorAll(sel)];
  for (const owned of __prIdRefs(el, el.getAttribute('aria-owns'))) {
    if (owned.matches(sel)) out.push(owned);
    out.push(...owned.querySelectorAll(sel));
  }
  return out;
}

function __prContentText(el, o) {
  const tokens = [];
  const skipNotRendered = !o.includeHidden && !__prInHiddenRef(o);
  const visit = (node, skipSlotted) => {
    if (skipSlotted && node.assignedSlot) return;
    if (node.nodeType === 1) {
      const display = __prStyle(node)?.display || 'inline';
      let token = __prTextAlt(node, o);
      if (display !== 'inline' || node.nodeName === 'BR') token = ' ' + token + ' ';
      tokens.push(token);
    } else if (node.nodeType === 3) {
      if (skipNotRendered && __prTextNodeNotRendered(node)) return;
      tokens.push(node.textContent || '');
    }
  };
  tokens.push(__prCssContent(el, '::before') || '');
  const own = __prCssContent(el);
  if (own !== undefined) {
    tokens.push(own);
  } else {
    const assigned = el.nodeName === 'SLOT' ? el.assignedNodes() : [];
    if (assigned.length) {
      for (const n of assigned) visit(n, false);
    } else {
      for (let c = el.firstChild; c; c = c.nextSibling) visit(c, true);
      if (el.shadowRoot) for (let c = el.shadowRoot.firstChild; c; c = c.nextSibling) visit(c, true);
      for (const owned of __prIdRefs(el, el.getAttribute('aria-owns'))) visit(owned, true);
    }
  }
  tokens.push(__prCssContent(el, '::after') || '');
  return tokens.join('');
}

// Text alternative of one element (accname 1.2 as Playwright implements it).
// `o.target`: 'self' for the element being named, 'descendant' below it.
function __prTextAlt(el, o) {
  if (o.visited.has(el)) return '';
  const child = { ...o, target: o.target === 'self' ? 'descendant' : o.target };

  if (!o.includeHidden) {
    if (__prIgnoredForAria(el) || (!__prInHiddenRef(o) && __prIsHiddenForAria(el))) {
      o.visited.add(el);
      return '';
    }
  }

  const labelledBy = __prLabelledByElements(el);
  if (!o.inLabelledBy) {
    const name = (labelledBy || []).map(ref => __prTextAlt(ref, {
      ...o,
      inLabelledBy: { hidden: __prIsHiddenForAria(ref) },
      inDescribedBy: undefined, target: undefined, inLabel: undefined, inNative: undefined,
    })).join(' ');
    if (name) return name;
  }

  const role = __prGetRole(el);
  const tag = __prTag(el);

  if (!!o.inLabel || !!o.inLabelledBy || o.target === 'descendant') {
    const isOwnLabel = [...(el.labels || [])].includes(el);
    const isOwnLabelledBy = (labelledBy || []).includes(el);
    if (!isOwnLabel && !isOwnLabelledBy) {
      if (role === 'textbox' || role === 'searchbox') {
        o.visited.add(el);
        return tag === 'INPUT' || tag === 'TEXTAREA' ? el.value : (el.textContent || '');
      }
      if (role === 'combobox' || role === 'listbox') {
        o.visited.add(el);
        let selected;
        if (tag === 'SELECT') {
          selected = [...el.selectedOptions];
          if (!selected.length && el.options.length) selected.push(el.options[0]);
        } else {
          const box = role === 'combobox' ? __prQueryInOwned(el, '*').find(e => __prGetRole(e) === 'listbox') : el;
          selected = box ? __prQueryInOwned(box, '[aria-selected="true" i]').filter(e => __prGetRole(e) === 'option') : [];
        }
        if (!selected.length && tag === 'INPUT') return el.value;
        return selected.map(opt => __prTextAlt(opt, child)).join(' ');
      }
      if (['progressbar', 'scrollbar', 'slider', 'spinbutton', 'meter'].includes(role)) {
        o.visited.add(el);
        if (el.hasAttribute('aria-valuetext')) return el.getAttribute('aria-valuetext') || '';
        if (el.hasAttribute('aria-valuenow')) return el.getAttribute('aria-valuenow') || '';
        return el.getAttribute('value') || '';
      }
      if (role === 'menu') {
        o.visited.add(el);
        return '';
      }
    }
  }

  const ariaLabel = el.getAttribute('aria-label') || '';
  if (__prTrimFlat(ariaLabel)) {
    o.visited.add(el);
    return ariaLabel;
  }

  if (role !== 'presentation' && role !== 'none') {
    if (tag === 'INPUT' && ['button', 'submit', 'reset'].includes(el.type)) {
      o.visited.add(el);
      const value = el.value || '';
      if (__prTrimFlat(value)) return value;
      if (el.type === 'submit') return 'Submit';
      if (el.type === 'reset') return 'Reset';
      return el.getAttribute('title') || '';
    }
    if (tag === 'INPUT' && el.type === 'file') {
      o.visited.add(el);
      const labels = el.labels || [];
      if (labels.length && !o.inLabelledBy) return __prNameFromLabels(labels, o);
      return 'Choose File';
    }
    if (tag === 'INPUT' && el.type === 'image') {
      o.visited.add(el);
      const labels = el.labels || [];
      if (labels.length && !o.inLabelledBy) return __prNameFromLabels(labels, o);
      const alt = el.getAttribute('alt') || '';
      if (__prTrimFlat(alt)) return alt;
      const title = el.getAttribute('title') || '';
      if (__prTrimFlat(title)) return title;
      return 'Submit';
    }
    if (!labelledBy && tag === 'BUTTON') {
      o.visited.add(el);
      const labels = el.labels || [];
      if (labels.length) return __prNameFromLabels(labels, o);
    }
    if (!labelledBy && tag === 'OUTPUT') {
      o.visited.add(el);
      const labels = el.labels || [];
      if (labels.length) return __prNameFromLabels(labels, o);
      return el.getAttribute('title') || '';
    }
    if (!labelledBy && ['TEXTAREA', 'SELECT', 'INPUT', 'METER', 'PROGRESS'].includes(tag)) {
      o.visited.add(el);
      const labels = el.labels || [];
      if (labels.length) return __prNameFromLabels(labels, o);
      const usePlaceholder = (tag === 'INPUT' && ['text', 'password', 'number', 'search', 'tel', 'email', 'url'].includes(el.type)) || tag === 'TEXTAREA';
      const placeholder = el.getAttribute('placeholder') || '';
      const title = el.getAttribute('title') || '';
      if (!usePlaceholder || title) return title;
      return placeholder;
    }
    if (!labelledBy && (tag === 'FIELDSET' || tag === 'FIGURE')) {
      o.visited.add(el);
      const want = tag === 'FIELDSET' ? 'LEGEND' : 'FIGCAPTION';
      for (let c = el.firstElementChild; c; c = c.nextElementSibling) {
        if (__prTag(c) === want) return __prTextAlt(c, { ...child, inNative: { hidden: __prIsHiddenForAria(c) } });
      }
      return el.getAttribute('title') || '';
    }
    if (tag === 'IMG') {
      o.visited.add(el);
      const alt = el.getAttribute('alt') || '';
      if (__prTrimFlat(alt)) return alt;
      return el.getAttribute('title') || '';
    }
    if (tag === 'TABLE') {
      o.visited.add(el);
      for (let c = el.firstElementChild; c; c = c.nextElementSibling) {
        if (__prTag(c) === 'CAPTION') return __prTextAlt(c, { ...child, inNative: { hidden: __prIsHiddenForAria(c) } });
      }
      const summary = el.getAttribute('summary') || '';
      if (summary) return summary;
    }
    if (tag === 'AREA') {
      o.visited.add(el);
      const alt = el.getAttribute('alt') || '';
      if (__prTrimFlat(alt)) return alt;
      return el.getAttribute('title') || '';
    }
    if (tag === 'SVG' || el.ownerSVGElement) {
      o.visited.add(el);
      for (let c = el.firstElementChild; c; c = c.nextElementSibling) {
        if (__prTag(c) === 'TITLE' && c.ownerSVGElement) {
          return __prTextAlt(c, { ...child, inLabelledBy: { hidden: __prIsHiddenForAria(c) } });
        }
      }
    }
    if (el.ownerSVGElement && tag === 'A') {
      const title = el.getAttribute('xlink:title') || '';
      if (__prTrimFlat(title)) {
        o.visited.add(el);
        return title;
      }
    }
  }

  const summaryContent = tag === 'SUMMARY' && role !== 'presentation' && role !== 'none';
  if (__prAllowsNameFromContent(role, o.target === 'descendant') || summaryContent
      || !!o.inLabelledBy || !!o.inDescribedBy || !!o.inLabel || !!o.inNative) {
    o.visited.add(el);
    const text = __prContentText(el, child);
    if (o.target === 'self' ? __prTrimFlat(text) : text) return text;
  }

  if ((role !== 'presentation' && role !== 'none') || tag === 'IFRAME' || tag === 'FRAME') {
    o.visited.add(el);
    const title = el.getAttribute('title') || '';
    if (__prTrimFlat(title)) return title;
  }

  o.visited.add(el);
  return '';
}

const __prProhibitsNaming = ['caption', 'code', 'definition', 'deletion', 'emphasis', 'generic',
  'insertion', 'mark', 'paragraph', 'presentation', 'strong', 'subscript', 'suggestion', 'superscript',
  'term', 'time'];

// Accessible name, as Playwright's `getByRole({ name })` and aria snapshots see it.
function __prAccName(el, includeHidden = false) {
  return __prWithCache(() => {
    const memo = includeHidden ? __prCache.nameHidden : __prCache.name;
    if (memo.has(el)) return memo.get(el);
    let name = '';
    if (!__prProhibitsNaming.includes(__prGetRole(el))) {
      name = __prFlat(__prTextAlt(el, { includeHidden, visited: new Set(), target: 'self' }));
    }
    memo.set(el, name);
    return name;
  });
}

// Accessible description, ported from Playwright 1.65 `roleUtils.ts`
// `getElementAccessibleDescription` (Copyright Microsoft Corporation, Apache License 2.0):
// `aria-describedby` (hidden targets included), else `aria-description`, else `title`.
function __prAccDescription(el, includeHidden = false) {
  return __prWithCache(() => {
    let text = '';
    if (el.hasAttribute('aria-describedby')) {
      const refs = __prIdRefs(el, el.getAttribute('aria-describedby'));
      text = refs.map(ref => __prTextAlt(ref, {
        includeHidden, visited: new Set(), inDescribedBy: { hidden: __prIsHiddenForAria(ref) },
      })).join(' ');
    } else if (el.hasAttribute('aria-description')) {
      text = el.getAttribute('aria-description') || '';
    } else {
      text = el.getAttribute('title') || '';
    }
    return __prFlat(text);
  });
}

// Accessible error message, per WAI-ARIA 1.2 `aria-errormessage` + `aria-invalid` spec and
// Playwright 1.65 `roleUtils.ts` `getElementAccessibleErrorMessage`:
// only exposed when `aria-invalid` is truthy (not missing, empty, or `"false"`), and referenced
// elements hidden from the accessibility tree are ignored.
function __prAccErrorMessage(el) {
  return __prWithCache(() => {
    if (__prAriaInvalid(el) === 'false') return '';
    const refs = (el.ariaErrorMessageElements && el.ariaErrorMessageElements.length)
      ? [...el.ariaErrorMessageElements]
      : __prIdRefs(el, el.getAttribute('aria-errormessage'));
    const parts = [];
    for (const ref of refs) {
      if (__prIsHiddenForAria(ref)) continue;
      const txt = __prTextAlt(ref, {
        includeHidden: false,
        visited: new Set(),
        inDescribedBy: { hidden: false },
      });
      if (txt) parts.push(txt);
    }
    return __prFlat(parts.join(' '));
  });
}

// Playwright 1.65 `roleUtils.ts` `getReadonly` (Copyright Microsoft Corporation, Apache License
// 2.0): true / false, or 'error' when the element can be neither edited nor read-only.
const __prReadonlyRoles = ['checkbox', 'combobox', 'grid', 'gridcell', 'listbox', 'radiogroup', 'slider',
  'spinbutton', 'textbox', 'columnheader', 'rowheader', 'searchbox', 'switch', 'treegrid'];
function __prReadonly(el) {
  if (['INPUT', 'TEXTAREA', 'SELECT'].includes(__prTag(el))) return el.hasAttribute('readonly');
  if (__prReadonlyRoles.includes(__prGetRole(el))) return __prAriaBool(el.getAttribute('aria-readonly')) === true;
  if (el.isContentEditable) return false;
  return 'error';
}

// Playwright 1.65 `injectedScript.ts` `retarget(node, 'follow-label')` (Copyright Microsoft
// Corporation, Apache License 2.0): a `<label>` (or text inside one) stands for its control.
function __prRetargetFollowLabel(el) {
  if (!el.matches('input, textarea, select') && !el.isContentEditable) {
    el = el.closest('button, [role=button], [role=checkbox], [role=radio]') || el;
  }
  if (!el.matches('a, input, textarea, button, select, option, optgroup, [role=link], [role=button], [role=checkbox], [role=radio]')
      && !el.isContentEditable) {
    const label = el.closest('label');
    if (label && label.control) el = label.control;
  }
  return el;
}

function __prNativelyDisabled(el) {
  const t = __prTag(el);
  if (!['BUTTON', 'INPUT', 'SELECT', 'TEXTAREA', 'OPTION', 'OPTGROUP'].includes(t)) return false;
  if (el.hasAttribute('disabled')) return true;
  if (t === 'OPTION' && el.closest('OPTGROUP[DISABLED]')) return true;
  const fs = el.closest('FIELDSET[DISABLED]');
  if (!fs) return false;
  const legend = fs.querySelector(':scope > LEGEND');
  return !legend || !legend.contains(el);
}

const __prDisabledRoles = ['application', 'button', 'composite', 'gridcell', 'group', 'input', 'link',
  'menuitem', 'scrollbar', 'separator', 'tab', 'checkbox', 'columnheader', 'combobox', 'grid', 'listbox',
  'menu', 'menubar', 'menuitemcheckbox', 'menuitemradio', 'option', 'radio', 'radiogroup', 'row',
  'rowheader', 'searchbox', 'select', 'slider', 'spinbutton', 'switch', 'tablist', 'textbox', 'toolbar',
  'tree', 'treegrid', 'treeitem'];

function __prAriaDisabledInChain(el) {
  const memo = __prCache ? __prCache.disabled : null;
  if (memo && memo.has(el)) return memo.get(el);
  const attr = (el.getAttribute('aria-disabled') || '').toLowerCase();
  let result;
  if (attr === 'true') result = true;
  else if (attr === 'false') result = false;
  else {
    const parent = __prParentOrHost(el);
    result = parent ? __prAriaDisabledInChain(parent) : false;
  }
  if (memo) memo.set(el, result);
  return result;
}

function __prAriaDisabled(el) {
  return __prNativelyDisabled(el) || (__prDisabledRoles.includes(__prGetRole(el)) && __prAriaDisabledInChain(el));
}

const __prCheckedRoles = ['checkbox', 'menuitemcheckbox', 'option', 'radio', 'switch', 'menuitemradio', 'treeitem'];
// true / false / 'mixed', or 'error' when the element cannot be checked at all.
function __prChecked(el, allowMixed) {
  const t = __prTag(el);
  if (allowMixed && t === 'INPUT' && el.indeterminate) return 'mixed';
  if (t === 'INPUT' && ['checkbox', 'radio'].includes(el.type)) return el.checked;
  if (__prCheckedRoles.includes(__prGetRole(el))) {
    const v = (el.getAttribute('aria-checked') || '').toLowerCase();
    if (v === 'true') return true;
    if (allowMixed && v === 'mixed') return 'mixed';
    return false;
  }
  return 'error';
}

const __prPressedRoles = ['button'];
function __prAriaPressed(el) {
  if (__prPressedRoles.includes(__prGetRole(el))) {
    const v = (el.getAttribute('aria-pressed') || '').toLowerCase();
    if (v === 'true') return true;
    if (v === 'mixed') return 'mixed';
  }
  return false;
}

const __prExpandedRoles = ['application', 'button', 'checkbox', 'combobox', 'gridcell', 'link', 'listbox',
  'menuitem', 'row', 'rowheader', 'tab', 'treeitem', 'columnheader', 'menuitemcheckbox', 'menuitemradio',
  'switch'];
function __prAriaExpanded(el) {
  if (__prTag(el) === 'DETAILS') return el.open;
  if (__prExpandedRoles.includes(__prGetRole(el))) return __prAriaBool(el.getAttribute('aria-expanded'));
  return undefined;
}

const __prLevelRoles = ['heading', 'listitem', 'row', 'treeitem'];
function __prAriaLevel(el) {
  const native = { H1: 1, H2: 2, H3: 3, H4: 4, H5: 5, H6: 6 }[__prTag(el)];
  if (native) return native;
  if (__prLevelRoles.includes(__prGetRole(el))) {
    const attr = el.getAttribute('aria-level');
    const v = attr === null ? Number.NaN : Number(attr);
    if (Number.isInteger(v) && v >= 1) return v;
  }
  return 0;
}

const __prSelectedRoles = ['gridcell', 'option', 'row', 'tab', 'rowheader', 'columnheader', 'treeitem'];
function __prAriaSelected(el) {
  if (__prTag(el) === 'OPTION') return el.selected;
  if (__prSelectedRoles.includes(__prGetRole(el))) return __prAriaBool(el.getAttribute('aria-selected')) === true;
  return false;
}

const __prInvalidRoles = ['application', 'checkbox', 'columnheader', 'combobox', 'gridcell', 'listbox',
  'radiogroup', 'rowheader', 'searchbox', 'slider', 'spinbutton', 'switch', 'textbox', 'tree'];
function __prAriaInvalid(el) {
  const v = (el.getAttribute('aria-invalid') || '').toLowerCase();
  if (!v || v.trim() === '' || v === 'false') return 'false';
  if (v === 'true' || v === 'grammar' || v === 'spelling') return v;
  return 'true';
}

// Name shown in diagnostics (previews, near matches): the accessible name, else a looser guess
// from labels and text. Never used for matching.
function __prAccessibleName(el) {
  const accName = __prAccName(el);
  if (accName) return accName;
  const labelledBy = el.getAttribute('aria-labelledby');
  if (labelledBy) {
    const rootNode = el.getRootNode();
    const ownerDoc = el.ownerDocument || document;
    const parts = labelledBy
      .split(/\s+/)
      .map(id => (rootNode?.getElementById?.(id) || ownerDoc.getElementById(id))?.innerText?.trim())
      .filter(Boolean);
    if (parts.length) return __prNormWs(parts.join(' '));
  }
  const ariaLabel = el.getAttribute('aria-label');
  if (ariaLabel && ariaLabel.trim()) return __prNormWs(ariaLabel);
  const forLabel = __prFindLabelTextFor(el);
  if (forLabel && forLabel.trim()) return __prNormWs(forLabel);
  const closestLbl = el.closest('label');
  if (closestLbl) {
    const clone = closestLbl.cloneNode(true);
    clone.querySelectorAll('input,select,textarea').forEach(n => n.remove());
    const txt = __prNormWs(clone.innerText);
    if (txt) return txt;
  }
  for (const attr of ['alt', 'title', 'placeholder']) {
    const v = el.getAttribute(attr);
    if (v && v.trim()) return __prNormWs(v);
  }
  if (el.tagName === 'INPUT' && ['submit', 'button', 'reset'].includes((el.type || '').toLowerCase()) && el.value) {
    return __prNormWs(el.value);
  }
  return __prNormWs(el.innerText || el.textContent || '');
}

// Playwright's `elementText`: text content through open shadow roots, the value of an input
// button, nothing for scripts, styles and the document head.
function __prElementText(root) {
  const skip = (n) => n.nodeName === 'SCRIPT' || n.nodeName === 'NOSCRIPT' || n.nodeName === 'STYLE'
    || (n.ownerDocument && n.ownerDocument.head && n.ownerDocument.head.contains(n));
  const walk = (n) => {
    if (skip(n)) return '';
    if (n.nodeName === 'INPUT' && ['submit', 'button', 'reset'].includes(n.type)) return n.value;
    let full = '';
    for (let c = n.firstChild; c; c = c.nextSibling) {
      if (c.nodeType === 3) full += c.nodeValue || '';
      else if (c.nodeType === 1) full += walk(c);
    }
    if (n.shadowRoot) full += walk(n.shadowRoot);
    return full;
  };
  return walk(root);
}

function __prScrollIntoViewChain(el) {
  const chain = [];
  let cur = el;
  while (cur) {
    chain.push(cur);
    const frameEl = cur.ownerDocument?.defaultView?.frameElement;
    cur = frameEl || null;
  }
  chain.reverse();
  for (const node of chain) {
    try { node.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' }); } catch (_) {}
  }
}

// Playwright's `enabled` state: not disabled natively (including through a disabled
// `<fieldset>` or `<optgroup>`) nor by `aria-disabled` where the role supports it.
function __prIsEnabled(el) {
  return !__prAriaDisabled(el);
}

function __prIsChecked(el) {
  if (typeof el.checked === 'boolean') return el.checked;
  const ariaChecked = el.getAttribute('aria-checked');
  if (ariaChecked !== null) return ariaChecked === 'true';
  if (
    !el.isContentEditable &&
    !(el.matches && el.matches('a, input, textarea, button, select, option, optgroup, [role=link], [role=button], [role=checkbox], [role=radio]'))
  ) {
    const lbl = el.closest && el.closest('label');
    if (lbl && lbl.control && typeof lbl.control.checked === 'boolean') {
      return lbl.control.checked;
    }
  }
  return false;
}

// Playwright's `:visible` pseudo-class in a CSS selector, which native `querySelectorAll`
// rejects. Splits the selector list at top-level commas and each complex selector into
// compounds at top-level combinators, and takes `:visible` out of each compound (at the top
// level only: `:visible` nested in `:is()` / `:not()` / `:has()` stays unsupported). Returns
// null when the selector has no top-level `:visible`, or is malformed (a leading or trailing
// combinator, an empty list entry), so the native path runs and rejects it as before.
// Known gap: a compound with `:scope` is checked with `el.matches`, where `:scope` is the
// element itself, so `:scope` combined with `:visible` is not anchored to the locator's root.
function __prCompileVisibleCss(selector) {
  const isIdent = (c) => c === '\\' || /[\w\-\u0080-\uffff]/.test(c);
  const complexes = [];
  let compounds = [];
  let combinators = [];
  let current = '';
  let visible = false;
  let sawVisible = false;
  let malformed = false;
  let pendingCombinator = null;
  let depth = 0;
  let quote = null;
  const endCompound = () => {
    const sel = current.trim();
    if (sel || visible) {
      if (pendingCombinator !== null && !compounds.length && pendingCombinator !== ' ') malformed = true;
      if (pendingCombinator !== null && compounds.length) combinators.push(pendingCombinator);
      compounds.push({ selector: sel || '*', visible });
    }
    current = '';
    visible = false;
    pendingCombinator = null;
  };
  const endComplex = () => {
    if (!current.trim() && !visible && pendingCombinator !== null && pendingCombinator !== ' ') malformed = true;
    endCompound();
    if (!compounds.length) malformed = true;
    complexes.push({ compounds, combinators });
    compounds = [];
    combinators = [];
  };
  for (let i = 0; i < selector.length; i++) {
    const c = selector[i];
    if (c === '\\') {
      current += c + (selector[i + 1] ?? '');
      i++;
      continue;
    }
    if (quote) {
      if (c === quote) quote = null;
      current += c;
      continue;
    }
    if (c === '"' || c === "'") {
      quote = c;
      current += c;
      continue;
    }
    if (c === '(' || c === '[') depth++;
    if (c === ')' || c === ']') depth--;
    if (depth > 0 || c === ')' || c === ']') {
      current += c;
      continue;
    }
    if (c === ',') {
      endComplex();
      continue;
    }
    if (c === '>' || c === '+' || c === '~' || /\s/.test(c)) {
      if (current.trim() || visible) endCompound();
      if (!/\s/.test(c)) pendingCombinator = c;
      else if (pendingCombinator === null && compounds.length) pendingCombinator = ' ';
      continue;
    }
    if (c === ':' && selector[i - 1] !== ':' && selector[i + 1] !== ':'
        && selector.slice(i + 1, i + 8).toLowerCase() === 'visible'
        && !isIdent(selector[i + 8] ?? '') && selector[i + 8] !== '(') {
      visible = true;
      sawVisible = true;
      i += 7;
      continue;
    }
    current += c;
  }
  endComplex();
  if (!sawVisible || malformed) return null;
  const stripped = complexes.map(cx => cx.compounds.map((cp, k) =>
    (k > 0 ? ` ${cx.combinators[k - 1]} ` : '') + cp.selector).join('')).join(', ');
  const matchFrom = (el, cx, k) => {
    const cp = cx.compounds[k];
    if (!el.matches(cp.selector)) return false;
    if (cp.visible && !__prIsVisible(el)) return false;
    if (k === 0) return true;
    switch (cx.combinators[k - 1]) {
      case '>': return !!el.parentElement && matchFrom(el.parentElement, cx, k - 1);
      case '+': return !!el.previousElementSibling && matchFrom(el.previousElementSibling, cx, k - 1);
      case '~':
        for (let s = el.previousElementSibling; s; s = s.previousElementSibling) {
          if (matchFrom(s, cx, k - 1)) return true;
        }
        return false;
      default:
        for (let a = el.parentElement; a; a = a.parentElement) {
          if (matchFrom(a, cx, k - 1)) return true;
        }
        return false;
    }
  };
  const matches = (el) => complexes.some(cx =>
    cx.compounds.length > 0 && matchFrom(el, cx, cx.compounds.length - 1));
  return { selector: stripped, matches };
}

function __prEvalStep(roots, step, scopeRoots) {
  const dedup = (arr) => {
    const seen = new Set();
    const out = [];
    for (const el of arr) {
      if (!seen.has(el)) {
        seen.add(el);
        out.push(el);
      }
    }
    return out;
  };

  const candidatesFromRoots = (rList) => {
    const all = [];
    for (const r of rList) all.push(...__prAllElements(r, false));
    return dedup(all);
  };

  switch (step.kind) {
    case 'css': {
      const visibleCss = __prCompileVisibleCss(step.selector);
      const selector = visibleCss ? visibleCss.selector : step.selector;
      const splitCommaCss = (sel) => {
        if (!sel || !sel.trim()) return [];
        const parts = [];
        let br = 0, pr = 0, q = '', start = 0;
        for (let i = 0; i < sel.length; i++) {
          const c = sel[i];
          if (q) { if (c === '\\') i++; else if (c === q) q = ''; continue; }
          if (c === '"' || c === "'") { q = c; continue; }
          if (c === '[') { br++; continue; }
          if (c === ']') { if (br > 0) br--; continue; }
          if (c === '(') { pr++; continue; }
          if (c === ')') { if (pr > 0) pr--; continue; }
          if (br === 0 && pr === 0 && c === ',') {
            const p = sel.slice(start, i).trim();
            if (!p) return [];
            parts.push(p);
            start = i + 1;
          }
        }
        const tail = sel.slice(start).trim();
        if (!tail) return [];
        parts.push(tail);
        return parts;
      };
      const splitDescendantCss = (sel) => {
        const splits = [];
        let br = 0, pr = 0, q = '';
        for (let i = 0; i < sel.length; i++) {
          const c = sel[i];
          if (q) { if (c === '\\') i++; else if (c === q) q = ''; continue; }
          if (c === '"' || c === "'") { q = c; continue; }
          if (c === '[') { br++; continue; }
          if (c === ']') { if (br > 0) br--; continue; }
          if (c === '(') { pr++; continue; }
          if (c === ')') { if (pr > 0) pr--; continue; }
          if (br === 0 && pr === 0 && /\s/.test(c)) {
            let j = i;
            while (j < sel.length && /\s/.test(sel[j])) j++;
            const prev = sel.slice(0, i).trimEnd();
            const next = sel.slice(j).trimStart();
            const prevLast = prev[prev.length - 1];
            const nextFirst = next[0];
            if (prev && next
                && prevLast !== '>' && prevLast !== '+' && prevLast !== '~' && prevLast !== ','
                && nextFirst !== '>' && nextFirst !== '+' && nextFirst !== '~' && nextFirst !== ',') {
              splits.push([prev, next]);
            }
            i = j - 1;
          }
        }
        return splits;
      };
      const shadowHostsMemo = new WeakMap();
      const getShadowHosts = (scopeRoot) => {
        let h = shadowHostsMemo.get(scopeRoot);
        if (!h) {
          h = __prAllElements(scopeRoot, true).filter(n => !!n.shadowRoot);
          shadowHostsMemo.set(scopeRoot, h);
        }
        return h;
      };
      const queryMemo = new WeakMap();
      const queryBranch = (branchSel, scopeRoot) => {
        let byRoot = queryMemo.get(scopeRoot);
        if (!byRoot) { byRoot = new Map(); queryMemo.set(scopeRoot, byRoot); }
        const cached = byRoot.get(branchSel);
        if (cached) return cached;
        const res = [];
        byRoot.set(branchSel, res);
        const doc = scopeRoot.ownerDocument || document;
        const host = scopeRoot === doc.documentElement ? doc : scopeRoot;
        try {
          host.querySelectorAll(branchSel).forEach(el => res.push(el));
        } catch (_) {}
        const shadowHosts = getShadowHosts(scopeRoot);
        if (shadowHosts.length === 0) return res;
        for (const sh of shadowHosts) {
          try {
            sh.shadowRoot.querySelectorAll(branchSel).forEach(el => res.push(el));
          } catch (_) {}
        }
        for (const [hostPart, innerPart] of splitDescendantCss(branchSel)) {
          for (const h of queryBranch(hostPart, scopeRoot)) {
            if (h && h.shadowRoot) {
              for (const innerEl of queryBranch(innerPart, h.shadowRoot)) res.push(innerEl);
            }
          }
        }
        const uniq = dedup(res);
        byRoot.set(branchSel, uniq);
        return uniq;
      };
      const rootChain = (n) => {
        const chain = [];
        let cur = n;
        while (cur) {
          chain.unshift(cur);
          const rn = cur.getRootNode ? cur.getRootNode() : null;
          cur = (rn && rn.nodeType === 11 && rn.host) ? rn.host : null;
        }
        return chain;
      };
      const compareComposed = (a, b) => {
        if (a === b) return 0;
        if (a.getRootNode && b.getRootNode && a.getRootNode() === b.getRootNode()) {
          return (a.compareDocumentPosition(b) & 4) ? -1 : 1;
        }
        const ca = rootChain(a), cb = rootChain(b);
        const len = Math.min(ca.length, cb.length);
        for (let i = 0; i < len; i++) {
          if (ca[i] !== cb[i]) {
            return (ca[i].compareDocumentPosition(cb[i]) & 4) ? -1 : 1;
          }
        }
        return ca.length - cb.length;
      };
      const branches = splitCommaCss(selector);
      if (branches.length === 0) return [];
      try {
        document.createDocumentFragment().querySelector(selector);
      } catch (_) {
        return [];
      }
      const out = [];
      for (const r of roots) {
        if (branches.length === 1) {
          for (const hit of queryBranch(branches[0], r)) out.push(hit);
        } else {
          const rHits = [];
          for (const b of branches) {
            for (const hit of queryBranch(b, r)) rHits.push(hit);
          }
          const sorted = dedup(rHits).sort(compareComposed);
          for (const hit of sorted) out.push(hit);
        }
      }
      if (!visibleCss) return dedup(out);
      return __prWithCache(() => dedup(out).filter(el => {
        try { return visibleCss.matches(el); } catch (_) { return false; }
      }));
    }
    case 'x_path': {
      const out = [];
      for (const r of roots) {
        try {
          const doc = r.ownerDocument || document;
          const expr = (r !== doc.documentElement && step.expression.startsWith('//'))
            ? '.' + step.expression
            : step.expression;
          const snap = doc.evaluate(expr, r, null, XPathResult.ORDERED_NODE_SNAPSHOT_TYPE, null);
          for (let i = 0; i < snap.snapshotLength; i++) {
            const node = snap.snapshotItem(i);
            if (node && node.nodeType === 1) out.push(node);
          }
        } catch (_) {}
      }
      return dedup(out);
    }
    case 'role': {
      // Playwright's role engine: ARIA role and states, outside-the-tree elements skipped unless
      // `includeHidden`, accessible name compared whitespace-normalised.
      const targetRole = step.role.toLowerCase();
      const includeHidden = !!step.include_hidden;
      return __prWithCache(() => candidatesFromRoots(roots).filter(el => {
        if (__prGetRole(el) !== targetRole) return false;
        if (step.selected !== null && step.selected !== undefined && __prAriaSelected(el) !== step.selected) return false;
        if (step.checked !== null && step.checked !== undefined && __prChecked(el, true) !== step.checked) return false;
        if (step.pressed !== null && step.pressed !== undefined && __prAriaPressed(el) !== step.pressed) return false;
        if (step.expanded !== null && step.expanded !== undefined && __prAriaExpanded(el) !== step.expanded) return false;
        if (step.level !== null && step.level !== undefined && __prAriaLevel(el) !== step.level) return false;
        if (step.disabled !== null && step.disabled !== undefined && __prAriaDisabled(el) !== step.disabled) return false;
        if (!includeHidden && __prIsHiddenForAria(el)) return false;
        if (step.name) {
          if (!__prMatches(__prAccName(el, includeHidden), step.name, !!step.exact, !step.exact)) return false;
        }
        return true;
      }));
    }
    case 'text': {
      // Include matched element roots themselves (excluding `documentElement`) interleaved in DOM
      // order so chained locators like `locator('.react-flow__node').getByText('Node A')` match
      // direct text inside light DOM & Shadow DOM elements without scrambling `.first()` order (#212).
      const all = dedup(roots.flatMap(r => {
        const self = (r && r.nodeType === 1 && r !== (r.ownerDocument || document).documentElement) ? [r] : [];
        return [...self, ...candidatesFromRoots([r])];
      }));
      const matching = all.filter(el => {
        if (['HEAD', 'SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'TITLE'].includes(el.tagName)) return false;
        if (el.closest && el.closest('head, template')) return false;
        return __prMatches(el.innerText || el.textContent || '', step.matcher, !!step.exact, !step.exact);
      });
      // Leaf-most filter: omit ancestor if a composed/Shadow DOM descendant also matches
      return matching.filter(el => !matching.some(other => other !== el && __prComposedContains(el, other)));
    }
    case 'label': {
      // Playwright's `getElementLabels`: `aria-labelledby` targets, else `aria-label`, else the
      // `<label>`s of a labelable control. Hidden elements match too, as in Playwright.
      const out = [];
      for (const el of candidatesFromRoots(roots)) {
        let labels;
        const refs = __prLabelledByElements(el);
        if (refs) {
          labels = refs.map(__prElementText);
        } else {
          const aria = el.getAttribute('aria-label');
          if (aria !== null && aria.trim()) {
            labels = [aria];
          } else {
            const tag = el.nodeName;
            const labelable = ['BUTTON', 'METER', 'OUTPUT', 'PROGRESS', 'SELECT', 'TEXTAREA'].includes(tag)
              || (tag === 'INPUT' && el.type !== 'hidden');
            labels = labelable && el.labels ? [...el.labels].map(__prElementText) : [];
          }
        }
        if (labels.some(text => __prMatches(text, step.matcher, !!step.exact, !step.exact))) out.push(el);
      }
      return dedup(out);
    }
    case 'placeholder': {
      return candidatesFromRoots(roots).filter(el => {
        const ph = el.getAttribute('placeholder');
        return ph !== null && __prMatches(ph, step.matcher, !!step.exact, !step.exact);
      });
    }
    case 'alt_text': {
      return candidatesFromRoots(roots).filter(el => {
        const alt = el.getAttribute('alt');
        return alt !== null && __prMatches(alt, step.matcher, !!step.exact, !step.exact);
      });
    }
    case 'title': {
      return candidatesFromRoots(roots).filter(el => {
        const t = el.getAttribute('title');
        return t !== null && __prMatches(t, step.matcher, !!step.exact, !step.exact);
      });
    }
    case 'test_id': {
      const attr = step.attribute || 'data-testid';
      return candidatesFromRoots(roots).filter(el => {
        const tid = el.getAttribute(attr);
        return tid !== null && __prMatches(tid, step.matcher, true, false);
      });
    }
    case 'filter': {
      return roots.filter(el => {
        if (typeof step.visible === 'boolean' && __prIsVisible(el) !== step.visible) return false;
        const txt = el.innerText || el.textContent || '';
        if (step.has_text && !__prMatches(txt, step.has_text, false, true)) return false;
        if (step.has_not_text && __prMatches(txt, step.has_not_text, false, true)) return false;
        if (step.has && __prEvalChain([el], step.has).length === 0) return false;
        if (step.has_not && __prEvalChain([el], step.has_not).length > 0) return false;
        return true;
      });
    }
    case 'and': {
      const otherSet = new Set(__prEvalChain(scopeRoots, step.other));
      return roots.filter(el => otherSet.has(el));
    }
    case 'or': {
      const right = __prEvalChain(scopeRoots, step.other);
      return dedup([...roots, ...right]);
    }
    case 'nth': {
      if (roots.length === 0) return [];
      if (step.index === -1) return [roots[roots.length - 1]];
      if (step.index >= 0 && step.index < roots.length) return [roots[step.index]];
      return [];
    }
    case 'enter_frame': {
      const docs = [];
      for (const r of roots) {
        try {
          if ((r.tagName === 'IFRAME' || r.tagName === 'FRAME') && r.contentDocument && r.contentDocument.documentElement) {
            docs.push(r.contentDocument.documentElement);
          }
        } catch (_) {}
      }
      return dedup(docs);
    }
    default:
      return [];
  }
}

function __prEvalChain(initialRoots, chain) {
  const roots = (initialRoots || []).filter(Boolean);
  if (roots.length === 0) return [];
  const scopeRoots = roots;
  let current = roots;
  for (const step of (chain?.steps || [])) {
    current = __prEvalStep(current, step, scopeRoots);
  }
  return current;
}

function __prDescribeEl(el) {
  const tag = el.tagName.toLowerCase();
  const role = __prGetRole(el);
  const name = __prAccessibleName(el).slice(0, 48);
  return `${tag}${role ? `[role=${role}]` : ''}${name ? ` "${name}"` : ''}`;
}

function __prObserveDeepDom(onMutation) {
  const observed = new WeakSet();
  const observers = [];
  let stopped = false;
  const OPTS = { childList: true, subtree: true, attributes: true, characterData: true };

  const attachRoot = (root) => {
    if (stopped || !root || observed.has(root)) return;
    observed.add(root);
    try {
      const obs = new MutationObserver((records) => {
        if (stopped) return;
        for (const r of records) {
          if (r.addedNodes && r.addedNodes.length) {
            for (const n of r.addedNodes) {
              if (n && n.nodeType === 1) scanSubtree(n);
            }
          }
        }
        onMutation();
      });
      obs.observe(root, OPTS);
      observers.push(obs);
    } catch (_) {}
  };

  const scanSubtree = (node) => {
    if (stopped || !node) return;
    try {
      if (node.nodeType === 1 && node.shadowRoot) {
        attachRoot(node.shadowRoot);
        scanSubtree(node.shadowRoot);
      }
      if (node.nodeType === 1 && (node.tagName === 'IFRAME' || node.tagName === 'FRAME') && node.contentDocument && node.contentDocument.documentElement) {
        attachRoot(node.contentDocument.documentElement);
        scanSubtree(node.contentDocument.documentElement);
      }
      if (node.querySelectorAll) {
        for (const el of node.querySelectorAll('*')) {
          if (el.shadowRoot) {
            attachRoot(el.shadowRoot);
            scanSubtree(el.shadowRoot);
          }
          if ((el.tagName === 'IFRAME' || el.tagName === 'FRAME') && el.contentDocument && el.contentDocument.documentElement) {
            attachRoot(el.contentDocument.documentElement);
            scanSubtree(el.contentDocument.documentElement);
          }
        }
      }
    } catch (_) {}
  };

  if (typeof MutationObserver === 'function' && document.documentElement) {
    attachRoot(document.documentElement);
    scanSubtree(document.documentElement);
  }

  return {
    rescan() {
      if (!stopped && typeof MutationObserver === 'function' && document.documentElement) {
        attachRoot(document.documentElement);
        scanSubtree(document.documentElement);
      }
    },
    disconnect() {
      if (stopped) return;
      stopped = true;
      for (const obs of observers) {
        try { obs.disconnect(); } catch (_) {}
      }
      observers.length = 0;
    },
    count() {
      return observers.length;
    },
  };
}
"#
    };
}
const LOCATOR_RUNTIME_CORE: &str = locator_runtime_core_js!();

/// Aria tree, template matching and YAML rendering, installed once as part of
/// [`LOCATOR_RUNTIME_INSTALL_JS`] in the `"playright"` isolated world.
macro_rules! aria_snapshot_js {
    () => {
        r#"
// ---- Aria snapshots: tree, template matching, YAML rendering. ----
// Ported from Playwright 1.65 `packages/injected/src/ariaSnapshot.ts`,
// `ariaSnapshotDistiller.ts`, `packages/isomorphic/ariaSnapshotRenderer.ts` and `yaml.ts`
// (Copyright Microsoft Corporation, Apache License 2.0), in its default (assertion) mode.
function __prNormWhite(text) {
  return String(text).replace(/[\u200b\u00ad]/g, '').trim().replace(/\s+/g, ' ');
}

function __prTruncateDataUrl(url) {
  if (!url.startsWith('data:')) return url;
  const comma = url.indexOf(',');
  return comma === -1 ? url : url.slice(0, comma + 1) + '…';
}

function __prToAriaNode(el) {
  if (el.nodeName === 'IFRAME' || el.nodeName === 'FRAME') {
    return { role: 'iframe', name: '', children: [], props: {}, box: __prBox(el) };
  }
  const role = __prGetRole(el) || null;
  if (!role || role === 'presentation' || role === 'none') return null;
  const name = __prAccName(el);
  const box = __prBox(el);
  if (role === 'generic' && box.inline && el.childNodes.length === 1 && el.childNodes[0].nodeType === 3) return null;
  const node = { role, name: __prNormWhite(name), children: [], props: {}, box };
  if (__prCheckedRoles.includes(role)) {
    const c = __prChecked(el, true);
    node.checked = c === 'error' ? false : c;
  }
  if (__prDisabledRoles.includes(role)) node.disabled = __prAriaDisabled(el);
  if (__prExpandedRoles.includes(role)) node.expanded = __prAriaExpanded(el);
  if (__prInvalidRoles.includes(role)) {
    const inv = __prAriaInvalid(el);
    node.invalid = inv === 'false' ? false : inv === 'true' ? true : inv;
  }
  if (__prLevelRoles.includes(role)) node.level = __prAriaLevel(el);
  if (__prPressedRoles.includes(role)) node.pressed = __prAriaPressed(el);
  if (__prSelectedRoles.includes(role)) node.selected = __prAriaSelected(el);
  if ((el.nodeName === 'INPUT' || el.nodeName === 'TEXTAREA') && 'value' in el) {
    if (el.type !== 'checkbox' && el.type !== 'radio' && el.type !== 'file') node.children = [el.value];
  }
  return node;
}

function __prAriaTree(rootEl) {
  return __prWithCache(() => {
    const visited = new Set();
    const root = { role: 'fragment', name: '', children: [], props: {}, box: __prBox(rootEl) };

    const visit = (ariaNode, node, parentVisible) => {
      if (visited.has(node)) return;
      visited.add(node);
      if (node.nodeType === 3 && node.nodeValue) {
        if (!parentVisible) return;
        if (__prTextNodeNotRendered(node)) return;
        if (ariaNode.role !== 'textbox') ariaNode.children.push(node.nodeValue || '');
        return;
      }
      if (node.nodeType !== 1) return;
      const el = node;
      // Assertion mode: only what the accessibility tree exposes.
      if (__prIsHiddenForAria(el)) return;
      const owned = [];
      if (el.hasAttribute('aria-owns')) {
        for (const id of el.getAttribute('aria-owns').split(/\s+/)) {
          const o = rootEl.ownerDocument.getElementById(id);
          if (o) owned.push(o);
        }
      }
      const child = __prToAriaNode(el);
      if (child && (el.getAttribute('aria-hidden') || '').toLowerCase() === 'true') child.props['aria-hidden'] = 'true';
      if (child) ariaNode.children.push(child);
      processElement(child || ariaNode, el, owned, true);
    };

    const processElement = (ariaNode, el, owned, parentVisible) => {
      const display = __prStyle(el)?.display || 'inline';
      const block = display !== 'inline' || el.nodeName === 'BR' ? ' ' : '';
      if (block) ariaNode.children.push(block);
      ariaNode.children.push(__prCssContent(el, '::before') || '');
      const assigned = el.nodeName === 'SLOT' ? el.assignedNodes() : [];
      if (assigned.length) {
        for (const c of assigned) visit(ariaNode, c, parentVisible);
      } else {
        for (let c = el.firstChild; c; c = c.nextSibling) {
          if (!c.assignedSlot) visit(ariaNode, c, parentVisible);
        }
        if (el.shadowRoot) {
          for (let c = el.shadowRoot.firstChild; c; c = c.nextSibling) visit(ariaNode, c, parentVisible);
        }
      }
      for (const c of owned) visit(ariaNode, c, parentVisible);
      ariaNode.children.push(__prCssContent(el, '::after') || '');
      if (block) ariaNode.children.push(block);
      if (ariaNode.children.length === 1 && ariaNode.name === ariaNode.children[0]) ariaNode.children = [];
      if (ariaNode.role === 'link' && el.hasAttribute('href')) ariaNode.props.url = __prTruncateDataUrl(el.getAttribute('href'));
      if (ariaNode.role === 'textbox' && el.hasAttribute('placeholder') && el.getAttribute('placeholder') !== ariaNode.name) {
        ariaNode.props.placeholder = el.getAttribute('placeholder');
      }
    };

    visit(root, rootEl, true);

    // Normalisation (the distiller's default plugins): merge adjacent text, drop empty text and
    // a lone text that repeats the name, unwrap empty generics.
    const mergeStrings = (node) => {
      const out = [];
      let buf = [];
      const flush = () => {
        if (!buf.length) return;
        const text = __prNormWhite(buf.join(''));
        if (text) out.push(text);
        buf = [];
      };
      for (const c of node.children) {
        if (typeof c === 'string') buf.push(c);
        else { flush(); out.push(c); }
      }
      flush();
      node.children = out;
      if (node.children.length === 1 && node.children[0] === node.name) node.children = [];
    };
    const traverse = (node) => {
      const out = [];
      for (const c of node.children) {
        if (typeof c === 'string') { out.push(c); continue; }
        traverse(c);
        mergeStrings(c);
        // A generic is unwrapped only when it has no name and no children here (no refs in
        // assertion mode): an empty `generic` carries nothing.
        if (c.role === 'generic' && !c.name && c.children.length === 0) continue;
        out.push(c);
      }
      node.children = out;
    };
    traverse(root);
    mergeStrings(root);
    return root;
  });
}

function __prAriaMatchesTextValue(text, tpl) {
  if (!tpl || !tpl.normalized) return true;
  if (!text) return false;
  if (text === tpl.normalized) return true;
  if (text === tpl.raw) return true;
  const raw = tpl.raw;
  let re = null;
  if (raw.startsWith('/') && raw.endsWith('/') && raw.length > 1) {
    try { re = new RegExp(raw.slice(1, -1)); } catch (_) { re = null; }
  }
  return re ? !!text.match(re) : false;
}

function __prAriaMatchesName(text, tpl) {
  if (!tpl) return true;
  if (!text) return false;
  if (typeof tpl === 'string') return text === tpl;
  return !!text.match(new RegExp(tpl.pattern));
}

function __prAriaMatchesNode(node, tpl, deepEqual) {
  if (typeof node === 'string' && tpl.kind === 'text') return __prAriaMatchesTextValue(node, tpl.text);
  if (node === null || typeof node !== 'object' || tpl.kind !== 'role') return false;
  if (tpl.role !== 'fragment' && tpl.role !== node.role) return false;
  for (const k of ['checked', 'disabled', 'expanded', 'invalid', 'level', 'pressed', 'selected']) {
    if (tpl[k] !== undefined && tpl[k] !== null && tpl[k] !== node[k]) return false;
  }
  if (!__prAriaMatchesName(node.name, tpl.name)) return false;
  if (!__prAriaMatchesTextValue(node.props.url, tpl.props && tpl.props.url)) return false;
  const kids = node.children || [];
  const tkids = tpl.children || [];
  if (tpl.containerMode === 'contain') return __prAriaContains(kids, tkids);
  if (tpl.containerMode === 'equal') return __prAriaListEqual(kids, tkids, false);
  if (tpl.containerMode === 'deep-equal' || deepEqual) return __prAriaListEqual(kids, tkids, true);
  return __prAriaContains(kids, tkids);
}

function __prAriaListEqual(kids, tkids, deepEqual) {
  if (tkids.length !== kids.length) return false;
  for (let i = 0; i < tkids.length; i++) {
    if (!__prAriaMatchesNode(kids[i], tkids[i], deepEqual)) return false;
  }
  return true;
}

// Every template child matches a distinct actual child, in order, gaps allowed.
function __prAriaContains(kids, tkids) {
  if (tkids.length > kids.length) return false;
  const cc = kids.slice();
  for (const t of tkids) {
    let c = cc.shift();
    while (c) {
      if (__prAriaMatchesNode(c, t, false)) break;
      c = cc.shift();
    }
    if (!c) return false;
  }
  return true;
}

// The template matches the first node, in document order, at any depth.
function __prAriaMatchesDeep(root, tpl) {
  const visit = (node) => {
    if (__prAriaMatchesNode(node, tpl, false)) return true;
    if (typeof node === 'string') return false;
    for (const c of node.children || []) if (visit(c)) return true;
    return false;
  };
  return visit(root);
}

function __prYamlNeedsQuotes(str) {
  if (str.length === 0) return true;
  if (/^\s|\s$/.test(str)) return true;
  if (/[\x00-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f]/.test(str)) return true;
  if (/^-/.test(str)) return true;
  if (/[\n:](\s|$)/.test(str)) return true;
  if (/\s#/.test(str)) return true;
  if (/[\n\r]/.test(str)) return true;
  if (/^[&*\],?!>|@"'#%]/.test(str)) return true;
  if (/[{}`]/.test(str)) return true;
  if (/^\[/.test(str)) return true;
  if (!isNaN(Number(str)) || ['y', 'n', 'yes', 'no', 'true', 'false', 'on', 'off', 'null', '~'].includes(str.toLowerCase())) return true;
  if (/^[-+]?\.(inf|nan)$/i.test(str)) return true;
  return false;
}

function __prYamlKey(str) {
  return __prYamlNeedsQuotes(str) ? `'` + str.replace(/'/g, `''`) + `'` : str;
}

function __prYamlValue(str) {
  if (!__prYamlNeedsQuotes(str)) return str;
  return '"' + str.replace(/[\\"\x00-\x1f\x7f-\x9f]/g, (c) => {
    switch (c) {
      case '\\': return '\\\\';
      case '"': return '\\"';
      case '\b': return '\\b';
      case '\f': return '\\f';
      case '\n': return '\\n';
      case '\r': return '\\r';
      case '\t': return '\\t';
      default: return '\\x' + c.charCodeAt(0).toString(16).padStart(2, '0');
    }
  }) + '"';
}

// The tree as Playwright prints it (`locator.ariaSnapshot()`, assertion diffs).
function __prAriaRender(root) {
  const toJson = (n) => {
    const j = { role: n.role };
    if (n.name) j.name = n.name;
    if (n.checked === 'mixed' || n.checked === true) j.checked = n.checked;
    if (n.disabled) j.disabled = true;
    if (n.expanded) j.expanded = true;
    if (n.invalid) j.invalid = n.invalid;
    if (n.level) j.level = n.level;
    if (n.pressed === 'mixed' || n.pressed === true) j.pressed = n.pressed;
    if (n.selected === true) j.selected = true;
    if (n.props.url !== undefined) j.url = n.props.url;
    if (n.props.placeholder !== undefined) j.placeholder = n.props.placeholder;
    if (n.props['aria-hidden'] !== undefined) j.ariaHidden = true;
    const single = n.children.length === 1 && typeof n.children[0] === 'string' ? n.children[0] : undefined;
    if (single !== undefined) j.text = single;
    else if (n.children.length) j.children = n.children.map(c => typeof c === 'string' ? c : toJson(c));
    return j;
  };
  const json = [];
  for (const n of root.role === 'fragment' ? root.children : [root]) {
    json.push(typeof n === 'string' ? { role: 'text', text: n } : toJson(n));
  }

  const lines = [];
  const indent = (d) => '  '.repeat(d);
  const visitText = (text, d) => {
    const esc = __prYamlValue(text);
    if (esc) lines.push(indent(d) + '- text: ' + esc);
  };
  const key = (n) => {
    let k = n.role;
    if (n.name && n.name.length <= 900) k += ' ' + JSON.stringify(n.name);
    if (n.checked === 'mixed') k += ' [checked=mixed]';
    if (n.checked === true) k += ' [checked]';
    if (n.disabled) k += ' [disabled]';
    if (n.expanded) k += ' [expanded]';
    if (n.invalid === 'grammar' || n.invalid === 'spelling') k += ` [invalid=${n.invalid}]`;
    if (n.invalid === true) k += ' [invalid]';
    if (n.level) k += ` [level=${n.level}]`;
    if (n.pressed === 'mixed') k += ' [pressed=mixed]';
    if (n.pressed === true) k += ' [pressed]';
    if (n.selected === true) k += ' [selected]';
    if (n.ariaHidden) k += ' [aria-hidden]';
    return k;
  };
  const visit = (n, d) => {
    if (n.role === 'text') { visitText(n.text || '', d); return; }
    const head = indent(d) + '- ' + __prYamlKey(key(n));
    const props = [];
    if (n.url !== undefined) props.push(['url', n.url]);
    if (n.placeholder !== undefined) props.push(['placeholder', n.placeholder]);
    if (n.text === undefined && !props.length && !(n.children && n.children.length)) {
      lines.push(head);
    } else if (n.text !== undefined && !props.length) {
      lines.push(head + ': ' + __prYamlValue(n.text));
    } else {
      lines.push(head + ':');
      for (const [p, v] of props) lines.push(indent(d + 1) + '- /' + p + ': ' + __prYamlValue(v));
      if (n.text !== undefined) visitText(n.text, d + 1);
      else for (const c of n.children || []) {
        if (typeof c === 'string') visitText(c, d + 1);
        else visit(c, d + 1);
      }
    }
  };
  for (const n of json) visit(n, 0);
  return lines.join('\n');
}
"#
    };
}

/// Version tag stamped on `globalThis.__prLocatorRuntime.v`.
pub const LOCATOR_RUNTIME_VERSION: u32 = 3;

/// Sentinel returned by compact per-step locator scripts when `globalThis.__prLocatorRuntime`
/// is missing or from an older version (e.g. after `document.open()` or before `NewDocument`
/// ran on an initial `about:blank`), signaling the engine to evaluate [`LOCATOR_RUNTIME_INSTALL_JS`]
/// once in that execution context and immediately re-run the compact step script.
pub const LOCATOR_RUNTIME_SENTINEL: &str = "__PR_NEEDS_RUNTIME__";

macro_rules! extract_resilient_selector_body_js {
    () => {
        r#"
  if (!el || !el.isConnected || el.nodeType !== 1) return null;
  const esc = (s) => JSON.stringify(String(s));
  const norm = (s) => String(s ?? '').replace(/\s+/g, ' ').trim();
  const root = (el.ownerDocument || document).documentElement;
  const resolvesToEl = (steps) => {
    try {
      const found = __prEvalChain([root], { steps });
      return found.length === 1 && found[0] === el;
    } catch (_) { return false; }
  };
  // Tries the substring form first, then `exact: true`.
  const pick = (make) => {
    if (resolvesToEl(make(false).steps)) return make(false).code;
    if (resolvesToEl(make(true).steps)) return make(true).code;
    return null;
  };
  const opts = (exact) => (exact ? ', exact: true' : '');

  const testId = el.getAttribute('data-testid');
  if (testId && resolvesToEl([{ kind: 'test_id', matcher: { match_kind: 'exact', value: testId } }])) {
    return `page.getByTestId(${esc(testId)})`;
  }

  // What a secret field holds is never allowed into its locator: an editable region is named
  // by its own content, so for a secret one the name and the text are skipped.
  let secretField = false;
  try { secretField = !!__prSecretFieldFn(el); } catch (_) { secretField = true; }
  const contentNamed = secretField && !!el.isContentEditable;

  const role = __prGetRole(el);
  const name = role && !contentNamed ? norm(__prAccName(el)) : '';
  if (role && name && name.length <= 120) {
    const code = pick((exact) => ({
      steps: [{ kind: 'role', role, name: { match_kind: 'substring', value: name }, exact }],
      code: `page.getByRole(${esc(role)}, { name: ${esc(name)}${opts(exact)} })`,
    }));
    if (code) return code;
  }

  const ariaLabel = norm(el.getAttribute('aria-label'));
  const nativeLabel = el.labels && el.labels.length ? norm(__prElementText(el.labels[0])) : '';
  const label = ariaLabel || nativeLabel;
  if (label) {
    const code = pick((exact) => ({
      steps: [{ kind: 'label', matcher: { match_kind: 'substring', value: label }, exact }],
      code: exact ? `page.getByLabel(${esc(label)}, { exact: true })` : `page.getByLabel(${esc(label)})`,
    }));
    if (code) return code;
  }

  const ph = el.getAttribute('placeholder');
  if (ph) {
    const code = pick((exact) => ({
      steps: [{ kind: 'placeholder', matcher: { match_kind: 'substring', value: ph }, exact }],
      code: exact ? `page.getByPlaceholder(${esc(ph)}, { exact: true })` : `page.getByPlaceholder(${esc(ph)})`,
    }));
    if (code) return code;
  }

  const txt = norm(el.innerText || '');
  if (txt && !secretField && txt.length <= 60
      && resolvesToEl([{ kind: 'text', matcher: { match_kind: 'substring', value: txt }, exact: true }])) {
    return `page.getByText(${esc(txt)}, { exact: true })`;
  }

  if (fallbackCss) return `page.locator(${esc(fallbackCss)})`;
  return null;
"#
    };
}

/// Idempotent `"playright"`-world installer for `globalThis.__prLocatorRuntime`.
///
/// Pre-installed once per isolated world via `Page.addScriptToEvaluateOnNewDocument({ worldName: "playright" })`
/// on Chromium and `WKUserScript(..., in: playrightWorld)` on WebKit, with automatic on-demand
/// installation whenever a step script returns [`LOCATOR_RUNTIME_SENTINEL`].
pub const LOCATOR_RUNTIME_INSTALL_JS: &str = concat!(
    r#"(() => {
  if (globalThis.__prLocatorRuntime && globalThis.__prLocatorRuntime.v === 2) return true;
"#,
    locator_runtime_core_js!(),
    aria_snapshot_js!(),
    "\n  const __prSecretFieldFn = ",
    crate::secret_field_fn_js!(),
    r#";

  async function __prRtResolveStrict(CHAIN, FORCE, HOVER, KEYBOARD, ATTACHED, TIMEOUT_MS, SKIP_FRAME_WAIT, POSITION) {
    const nextFrame = () => new Promise(resolve => {
      let done = false;
      const finish = () => { if (!done) { done = true; resolve(); } };
      const id = (window.__pr_native ? window.__pr_native.setTimeout : setTimeout)(finish, 34);
      if (typeof requestAnimationFrame === 'function') {
        ((window.__pr_native && window.__pr_native.requestAnimationFrame) || requestAnimationFrame)(() => { (window.__pr_native ? window.__pr_native.clearTimeout : clearTimeout)(id); finish(); });
      }
    });

    async function probeOnce() {
      const matched = __prEvalChain([document.documentElement], CHAIN);
      if (matched.length === 0) return { status: 'not_found' };
      if (matched.length > 1) {
        return {
          status: 'strict_violation',
          count: matched.length,
          previews: matched.slice(0, 3).map(__prDescribeEl),
        };
      }
      const el = matched[0];
      if (!el.isConnected) return { status: 'not_found' };
      if (!KEYBOARD && !ATTACHED) __prScrollIntoViewChain(el);
      if (!ATTACHED && !__prIsVisible(el)) return { status: 'not_visible' };
      if (KEYBOARD && !__prIsEnabled(el)) return { status: 'disabled' };
      if (!FORCE && !KEYBOARD && !ATTACHED) {
        let r1;
        let r2;
        if (SKIP_FRAME_WAIT) {
          r1 = __prTopViewportRect(el);
          r2 = r1;
        } else {
          await nextFrame();
          r1 = __prTopViewportRect(el);
          await nextFrame();
          r2 = __prTopViewportRect(el);
        }
        if (!el.isConnected) return { status: 'not_found' };
        if (r2.width <= 0 || r2.height <= 0 || !__prIsVisible(el)) return { status: 'not_visible' };
        if (
          Math.abs(r1.left - r2.left) > 1.0 ||
          Math.abs(r1.top - r2.top) > 1.0 ||
          Math.abs(r1.width - r2.width) > 1.0 ||
          Math.abs(r1.height - r2.height) > 1.0
        ) {
          return { status: 'not_stable' };
        }
        if (!HOVER && !__prIsEnabled(el)) return { status: 'disabled' };

        const hL = r2.visR > r2.visL ? r2.visL : r2.left;
        const hT = r2.visB > r2.visT ? r2.visT : r2.top;
        const hW = r2.visR > r2.visL ? (r2.visR - r2.visL) : r2.width;
        const hH = r2.visB > r2.visT ? (r2.visB - r2.visT) : r2.height;
        const csPos = POSITION ? getComputedStyle(el) : null;
        const padLeft = csPos ? (parseFloat(csPos.borderLeftWidth) || 0) : 0;
        const padTop = csPos ? (parseFloat(csPos.borderTopWidth) || 0) : 0;
        const points = POSITION
          ? [[r2.left + padLeft + POSITION.x, r2.top + padTop + POSITION.y]]
          : [
              [hL + hW * 0.5, hT + hH * 0.5],
              [hL + hW * 0.25, hT + hH * 0.5],
              [hL + hW * 0.75, hT + hH * 0.5],
              [hL + hW * 0.5, hT + hH * 0.25],
              [hL + hW * 0.5, hT + hH * 0.75],
            ];
        let lastBlocker = 'outside viewport';
        let readyPt = null;
        let readyHit = null;
        for (const [px, py] of points) {
          if (px < 0 || py < 0 || px > window.innerWidth || py > window.innerHeight) continue;
          const hit = __prDeepElementFromPoint(px, py);
          const associatedLabel = hit?.localName === 'label' && hit.control === el;
          if (hit && (associatedLabel || hit === el || __prComposedContains(el, hit) || __prComposedContains(hit, el))) {
            readyPt = { x: px, y: py };
            readyHit = hit;
            break;
          }
          if (hit) lastBlocker = __prDescribeEl(hit);
        }
        if (!readyPt) {
          return { status: 'obscured', blocker: lastBlocker };
        }
        window.__pr_loc_target = el;
        window.__pr_loc_hit = (readyHit !== el && !__prComposedContains(el, readyHit)) ? readyHit : null;
        return { status: 'ready', x: readyPt.x, y: readyPt.y };
      }
      const r = __prTopViewportRect(el);
      window.__pr_loc_target = el;
      window.__pr_loc_hit = null;
      if (POSITION) {
        const csForce = getComputedStyle(el);
        const fPadL = parseFloat(csForce.borderLeftWidth) || 0;
        const fPadT = parseFloat(csForce.borderTopWidth) || 0;
        return { status: 'ready', x: r.left + fPadL + POSITION.x, y: r.top + fPadT + POSITION.y };
      }
      return { status: 'ready', x: r.left + r.width * 0.5, y: r.top + r.height * 0.5 };
    }

    const first = await probeOnce();
    if (first.status === 'ready' || TIMEOUT_MS === 0) {
      return first;
    }

    return await new Promise((resolve) => {
      let done = false;
      let checking = false;
      let pendingCheck = false;
      let lastRes = first;
      const finish = (res) => {
        if (done) return;
        done = true;
        deepObs.disconnect();
        clearInterval(iv);
        (window.__pr_native ? window.__pr_native.clearTimeout : clearTimeout)(tm);
        resolve(res);
      };
      const check = async () => {
        if (done) return;
        if (checking) {
          pendingCheck = true;
          return;
        }
        checking = true;
        try {
          do {
            pendingCheck = false;
            const res = await probeOnce();
            lastRes = res;
            if (res.status === 'ready') {
              finish(res);
              return;
            }
          } while (pendingCheck && !done);
        } catch (_) {} finally {
          checking = false;
        }
      };
      const deepObs = __prObserveDeepDom(() => { void check(); });
      const iv = setInterval(() => { deepObs.rescan(); void check(); }, 60);
      const tm = (window.__pr_native ? window.__pr_native.setTimeout : setTimeout)(() => finish(lastRes), TIMEOUT_MS);
    });
  }

  async function __prRtQueryLocator(CHAIN, QUERY, TIMEOUT_MS) {
    if (QUERY.query === 'page_url') return window.location.href;
    if (QUERY.query === 'page_title') return document.title;
    if (QUERY.query === 'page_content') return document.documentElement ? document.documentElement.outerHTML : '';
    if (QUERY.query === 'count') {
      return __prEvalChain([document.documentElement], CHAIN).length;
    }

    const evalImmediate = () => {
      const matched = __prEvalChain([document.documentElement], CHAIN);
      if (QUERY.query === 'is_visible') {
        if (matched.length === 0) return { ok: true, value: false };
        if (matched.length > 1) return { strict_violation: true, count: matched.length, previews: matched.slice(0, 3).map(__prDescribeEl) };
        return { ok: true, value: __prIsVisible(matched[0]) };
      }
      if (matched.length === 0) return { not_found: true };
      if (matched.length > 1) return { strict_violation: true, count: matched.length, previews: matched.slice(0, 3).map(__prDescribeEl) };
      const el = matched[0];
      switch (QUERY.query) {
        case 'text_content': return { ok: true, value: el.textContent };
        case 'inner_text': return { ok: true, value: el.innerText };
        case 'input_value': return { ok: true, value: el.value ?? '' };
        case 'get_attribute': return { ok: true, value: el.getAttribute(QUERY.name) };
        case 'is_enabled': return { ok: true, value: __prIsEnabled(el) };
        case 'is_editable': {
          const target = __prRetargetFollowLabel(el);
          const readonly = __prReadonly(target);
          if (readonly === 'error') {
            return {
              ok: true,
              value: {
                __pr_query_error: 'Element is not an <input>, <textarea>, <select> or [contenteditable] and does not have a role allowing [aria-readonly]',
              },
            };
          }
          return { ok: true, value: !__prAriaDisabled(target) && !readonly };
        }
        case 'is_checked': return { ok: true, value: __prIsChecked(el) };
        case 'aria_snapshot': return { ok: true, value: __prAriaRender(__prAriaTree(el)) };
        case 'bounding_box': {
          if (!__prIsVisible(el)) return { ok: false, fallback_null: true };
          const r = __prTopViewportRect(el);
          if (r.width <= 0 && r.height <= 0) return { ok: false, fallback_null: true };
          return { ok: true, value: { x: r.left, y: r.top, width: r.width, height: r.height } };
        }
        default: return { ok: true, value: null };
      }
    };

    const immediate = evalImmediate();
    if (immediate.ok || TIMEOUT_MS <= 0) {
      return immediate.fallback_null ? { ok: true, value: null } : immediate;
    }

    return await new Promise((resolve) => {
      let done = false;
      let last = immediate;
      const finish = (v) => {
        if (done) return;
        done = true;
        deepObs.disconnect();
        clearInterval(iv);
        (window.__pr_native ? window.__pr_native.clearTimeout : clearTimeout)(tm);
        resolve(v);
      };
      const check = () => {
        if (done) return;
        try {
          const res = evalImmediate();
          last = res;
          if (res.ok) finish(res);
        } catch (_) {}
      };
      const deepObs = __prObserveDeepDom(check);
      const iv = setInterval(() => { deepObs.rescan(); check(); }, 60);
      const tm = (window.__pr_native ? window.__pr_native.setTimeout : setTimeout)(
        () => finish(last.strict_violation ? last : (last.fallback_null ? { ok: true, value: null } : { not_found: true })),
        TIMEOUT_MS
      );
    });
  }

  async function __prRtAssertLocator(CHAIN, ASSERT, NEGATE, TIMEOUT_MS) {
    function evaluateOnce() {
      const matched = __prEvalChain([document.documentElement], CHAIN);

      if (ASSERT.assert === 'to_have_count') {
        const rawOk = matched.length === ASSERT.count;
        const passed = NEGATE ? !rawOk : rawOk;
        return {
          passed,
          strict_violation: false,
          expected: String(ASSERT.count),
          actual: String(matched.length),
          message: passed ? '' : `expected count ${NEGATE ? 'not ' : ''}${ASSERT.count}, received ${matched.length}`,
        };
      }

      const isMultiText = ASSERT.match_all || (Array.isArray(ASSERT.expected) && ASSERT.expected.length > 1);
      if ((ASSERT.assert === 'to_have_text' || ASSERT.assert === 'to_contain_text' || ASSERT.assert === 'to_have_class') && isMultiText) {
        const expList = ASSERT.expected || [];
        const actualList = matched.map(node => {
          if (ASSERT.assert === 'to_have_class') return node.getAttribute('class') || '';
          return ASSERT.use_inner_text ? (node.innerText || '') : (node.textContent || node.innerText || '');
        });
        const exactMode = ASSERT.assert !== 'to_contain_text';
        const ignoreCase = !!ASSERT.ignore_case;
        let rawOk;
        if (ASSERT.assert === 'to_contain_text') {
          // Playwright `to.contain.text.array`: ordered subsequence match across matched elements.
          let mi = 0;
          let ri = 0;
          while (mi < expList.length && ri < actualList.length) {
            if (__prMatches(actualList[ri], expList[mi], false, ignoreCase, ignoreCase)) mi++;
            ri++;
          }
          rawOk = mi === expList.length;
        } else {
          rawOk = actualList.length === expList.length
            && expList.every((m, idx) => __prMatches(actualList[idx], m, exactMode, ignoreCase, ignoreCase));
        }
        const passed = NEGATE ? !rawOk : rawOk;
        const multiCall = ASSERT.assert === 'to_have_text'
          ? 'toHaveText(expected)'
          : ASSERT.assert === 'to_contain_text'
            ? 'toContainText(expected)'
            : 'toHaveClass(expected)';
        const expectedStr = JSON.stringify(expList.map(m => m?.value ?? `/${m?.source}/`));
        const actualStr = JSON.stringify(actualList.map(__prNormWs));
        return {
          passed,
          strict_violation: false,
          expected: NEGATE ? `not ${expectedStr}` : expectedStr,
          actual: actualStr,
          message: passed ? '' : `expect(locator).${NEGATE ? 'not.' : ''}${multiCall} failed\n\nExpected: ${NEGATE ? 'not ' : ''}${expectedStr}\nReceived: ${actualStr}`,
        };
      }

      if (matched.length > 1) {
        return {
          passed: false,
          strict_violation: true,
          expected: '1 element',
          actual: `${matched.length} elements: ${matched.slice(0, 3).map(__prDescribeEl).join(', ')}`,
          message: `strict mode violation: locator resolved to ${matched.length} elements`,
        };
      }

      if (ASSERT.assert === 'to_be_visible') {
        const rawOk = matched.length === 1 && __prIsVisible(matched[0]);
        const passed = NEGATE ? !rawOk : rawOk;
        const actualState = rawOk ? 'visible' : (matched.length === 0 ? 'not found' : 'hidden');
        const expectedState = NEGATE ? 'hidden' : 'visible';
        return {
          passed,
          strict_violation: false,
          expected: expectedState,
          actual: actualState,
          message: passed ? '' : `expect(locator).${NEGATE ? 'not.' : ''}toBeVisible() failed\nExpected: ${expectedState}\nReceived: ${actualState}`,
        };
      }

      if (ASSERT.assert === 'to_be_hidden') {
        const rawOk = matched.length === 0 || !__prIsVisible(matched[0]);
        const passed = NEGATE ? !rawOk : rawOk;
        const actualState = rawOk ? 'hidden' : 'visible';
        const expectedState = NEGATE ? 'visible' : 'hidden';
        return {
          passed,
          strict_violation: false,
          expected: expectedState,
          actual: actualState,
          message: passed ? '' : `expect(locator).${NEGATE ? 'not.' : ''}toBeHidden() failed\nExpected: ${expectedState}\nReceived: ${actualState}`,
        };
      }

      if (ASSERT.assert === 'to_be_attached') {
        const want = ASSERT.attached !== false;
        const isAttached = matched.length === 1;
        const rawOk = isAttached === want;
        const passed = NEGATE ? !rawOk : rawOk;
        const expectedStr = (NEGATE ? 'not ' : '') + (want ? 'attached' : 'detached');
        const actualStr = isAttached ? 'attached' : 'detached';
        const call = `toBeAttached(${want ? '' : '{ attached: false }'})`;
        return {
          passed,
          strict_violation: false,
          expected: expectedStr,
          actual: actualStr,
          message: passed ? '' : (isAttached
            ? `expect(locator).${NEGATE ? 'not.' : ''}${call} failed\n\nExpected: ${expectedStr}\nReceived: ${actualStr}`
            : `expect(locator).${NEGATE ? 'not.' : ''}${call} failed\n\nExpected: ${expectedStr}\nError: element(s) not found`),
        };
      }

      if (matched.length === 0) {
        return {
          passed: false,
          strict_violation: false,
          expected: ASSERT.assert,
          actual: 'not found',
          message: `locator matched 0 elements`,
        };
      }

      let el = matched[0];
      let rawOk = false;
      let expectedStr = '';
      let actualStr = '';
      let call = '';
      const showMatcher = (m) => m?.match_kind === 'regex' ? `/${m.source}/${m.flags || ''}` : JSON.stringify(m?.value ?? '');
      const matchesPlain = (actual, m) => {
        if (m.match_kind === 'regex') return new RegExp(m.source, (m.flags || '').replace(/g/g, '')).test(actual);
        return actual === m.value;
      };
      const fatal = (callName, expected, error) => ({
        passed: false,
        fatal: true,
        strict_violation: false,
        expected: (NEGATE ? 'not ' : '') + expected,
        actual: error,
        message: `expect(locator).${NEGATE ? 'not.' : ''}${callName} failed\n\nExpected: ${NEGATE ? 'not ' : ''}${expected}\nError: ${error}`,
      });

      switch (ASSERT.assert) {
        case 'to_be_empty': {
          const tag = __prTag(el);
          const empty = tag === 'INPUT' || tag === 'TEXTAREA' ? !el.value : !(el.textContent || '').trim();
          rawOk = empty;
          call = 'toBeEmpty()';
          expectedStr = 'empty';
          actualStr = empty ? 'empty' : 'notEmpty';
          break;
        }
        case 'to_be_editable': {
          const want = ASSERT.editable !== false;
          call = want ? 'toBeEditable()' : 'toBeEditable({ editable: false })';
          const target = __prRetargetFollowLabel(el);
          const readonly = __prReadonly(target);
          if (readonly === 'error') {
            return fatal(call, want ? 'editable' : 'readOnly',
              'Element is not an <input>, <textarea>, <select> or [contenteditable] and does not have a role allowing [aria-readonly]');
          }
          const disabled = __prAriaDisabled(target);
          const editable = !disabled && !readonly;
          rawOk = editable === want;
          expectedStr = want ? 'editable' : 'readOnly';
          actualStr = disabled ? 'disabled' : readonly ? 'readOnly' : 'editable';
          break;
        }
        case 'to_have_id': {
          const actual = el.id;
          rawOk = matchesPlain(actual, ASSERT.expected);
          call = 'toHaveId(expected)';
          expectedStr = showMatcher(ASSERT.expected);
          actualStr = JSON.stringify(actual);
          break;
        }
        case 'to_have_values': {
          call = 'toHaveValues(expected)';
          const shown = `[${ASSERT.expected.map(showMatcher).join(', ')}]`;
          const target = __prRetargetFollowLabel(el);
          if (__prTag(target) !== 'SELECT' || !target.multiple) {
            return fatal(call, shown, 'Not a select element with a multiple attribute');
          }
          const values = [...target.selectedOptions].map(o => o.value);
          rawOk = values.length === ASSERT.expected.length && values.every((v, i) => matchesPlain(v, ASSERT.expected[i]));
          expectedStr = shown;
          actualStr = `[${values.map(v => JSON.stringify(v)).join(', ')}]`;
          break;
        }
        case 'to_have_accessible_name':
        case 'to_have_accessible_description':
        case 'to_have_accessible_error_message': {
          const actual = ASSERT.assert === 'to_have_accessible_name'
            ? __prAccName(el)
            : ASSERT.assert === 'to_have_accessible_description'
              ? __prAccDescription(el)
              : __prAccErrorMessage(el);
          const ic = !!ASSERT.ignore_case;
          rawOk = __prMatches(actual, ASSERT.expected, true, ic, ic);
          call = ASSERT.assert === 'to_have_accessible_name'
            ? 'toHaveAccessibleName(expected)'
            : ASSERT.assert === 'to_have_accessible_description'
              ? 'toHaveAccessibleDescription(expected)'
              : 'toHaveAccessibleErrorMessage(expected)';
          expectedStr = showMatcher(ASSERT.expected);
          actualStr = JSON.stringify(actual);
          break;
        }
        case 'to_have_role': {
          const actual = __prWithCache(() => __prGetRole(el));
          rawOk = actual === ASSERT.role;
          call = 'toHaveRole(expected)';
          expectedStr = JSON.stringify(ASSERT.role);
          actualStr = JSON.stringify(actual);
          break;
        }
        case 'to_be_enabled':
          rawOk = __prIsEnabled(el);
          call = 'toBeEnabled()';
          expectedStr = 'enabled';
          actualStr = rawOk ? 'enabled' : 'disabled';
          break;
        case 'to_be_disabled':
          rawOk = !__prIsEnabled(el);
          call = 'toBeDisabled()';
          expectedStr = 'disabled';
          actualStr = rawOk ? 'disabled' : 'enabled';
          break;
        case 'to_be_checked':
          rawOk = __prIsChecked(el) === ASSERT.checked;
          call = ASSERT.checked ? 'toBeChecked()' : 'toBeChecked({ checked: false })';
          expectedStr = ASSERT.checked ? 'checked' : 'unchecked';
          actualStr = __prIsChecked(el) ? 'checked' : 'unchecked';
          break;
        case 'to_be_focused':
          rawOk = __prDeepActiveElement() === el;
          call = 'toBeFocused()';
          expectedStr = 'focused';
          actualStr = rawOk ? 'focused' : __prDescribeEl(__prDeepActiveElement() || document.body);
          break;
        case 'to_have_text': {
          const actual = ASSERT.use_inner_text ? (el.innerText || '') : (el.textContent || '');
          const m = ASSERT.expected[0];
          rawOk = __prMatches(actual, m, true, !!ASSERT.ignore_case, !!ASSERT.ignore_case);
          call = 'toHaveText(expected)';
          expectedStr = showMatcher(m);
          actualStr = JSON.stringify(__prNormWs(actual));
          break;
        }
        case 'to_contain_text': {
          const actual = el.innerText || el.textContent || '';
          const m = ASSERT.expected[0];
          rawOk = __prMatches(actual, m, false, !!ASSERT.ignore_case, !!ASSERT.ignore_case);
          call = 'toContainText(expected)';
          expectedStr = showMatcher(m);
          actualStr = JSON.stringify(__prNormWs(actual));
          break;
        }
        case 'to_have_value': {
          const actual = el.value ?? '';
          rawOk = __prMatches(actual, ASSERT.expected, true);
          call = 'toHaveValue(expected)';
          expectedStr = showMatcher(ASSERT.expected);
          actualStr = JSON.stringify(actual);
          break;
        }
        case 'to_have_attribute': {
          const actual = el.getAttribute(ASSERT.name);
          const ignoreCase = !!ASSERT.ignore_case;
          call = 'toHaveAttribute(expected)';
          if (ASSERT.expected) {
            rawOk = actual !== null && __prMatches(actual, ASSERT.expected, true, ignoreCase, ignoreCase);
            expectedStr = showMatcher(ASSERT.expected);
            actualStr = actual === null ? '<missing>' : JSON.stringify(actual);
          } else {
            rawOk = actual !== null;
            expectedStr = JSON.stringify(ASSERT.name);
            actualStr = actual === null ? '<missing>' : JSON.stringify(actual);
          }
          break;
        }
        case 'to_have_class': {
          const actual = el.getAttribute('class') || '';
          const m = ASSERT.expected[0];
          rawOk = __prMatches(actual, m, true);
          call = 'toHaveClass(expected)';
          expectedStr = showMatcher(m);
          actualStr = JSON.stringify(actual);
          break;
        }
        case 'to_match_aria_snapshot': {
          const tree = __prAriaTree(el);
          rawOk = __prAriaMatchesDeep(tree, ASSERT.template);
          expectedStr = ASSERT.expected;
          actualStr = __prAriaRender(tree);
          const passedAria = NEGATE ? !rawOk : rawOk;
          return {
            passed: passedAria,
            strict_violation: false,
            expected: NEGATE ? `not ${expectedStr}` : expectedStr,
            actual: actualStr,
            message: passedAria ? '' : `expect(locator).${NEGATE ? 'not.' : ''}toMatchAriaSnapshot(expected) failed\n\nExpected:\n${expectedStr}\n\nReceived:\n${actualStr}`,
          };
        }
      }

      const passed = NEGATE ? !rawOk : rawOk;
      if (call) {
        return {
          passed,
          strict_violation: false,
          expected: NEGATE ? `not ${expectedStr}` : expectedStr,
          actual: actualStr,
          message: passed ? '' : `expect(locator).${NEGATE ? 'not.' : ''}${call} failed\n\nExpected: ${NEGATE ? 'not ' : ''}${expectedStr}\nReceived: ${actualStr}`,
        };
      }
      return {
        passed,
        strict_violation: false,
        expected: NEGATE ? `not ${expectedStr}` : expectedStr,
        actual: actualStr,
        message: passed ? '' : `expect(locator).${NEGATE ? 'not.' : ''}${ASSERT.assert}(${JSON.stringify(expectedStr)}) failed`,
      };
    }

    const immediate = evaluateOnce();
    if (immediate.passed || immediate.fatal || TIMEOUT_MS <= 0) return immediate;

    return await new Promise((resolve) => {
      let done = false;
      let last = immediate;
      const finish = (r) => {
        if (done) return;
        done = true;
        deepObs.disconnect();
        window.removeEventListener('input', check, true);
        window.removeEventListener('change', check, true);
        window.removeEventListener('focusin', check, true);
        clearInterval(iv);
        (window.__pr_native ? window.__pr_native.clearTimeout : clearTimeout)(tm);
        resolve(r);
      };
      const check = () => {
        if (done) return;
        try {
          const r = evaluateOnce();
          last = r;
          if (r.passed || r.fatal) finish(r);
        } catch (_) {}
      };
      const deepObs = __prObserveDeepDom(check);
      window.addEventListener('input', check, true);
      window.addEventListener('change', check, true);
      window.addEventListener('focusin', check, true);
      const iv = setInterval(() => { deepObs.rescan(); check(); }, 80);
      const tm = (window.__pr_native ? window.__pr_native.setTimeout : setTimeout)(() => finish(last), TIMEOUT_MS);
    });
  }

  function __prRtAssertPageOnce(ASSERT, NEGATE) {
    const actual = ASSERT.assert === 'to_have_url' ? window.location.href : document.title;
    const rawOk = __prMatches(actual, ASSERT.expected, true);
    const passed = NEGATE ? !rawOk : rawOk;
    const expectedStr = ASSERT.expected?.value ?? `/${ASSERT.expected?.source}/`;
    return {
      passed,
      strict_violation: false,
      expected: NEGATE ? `not ${expectedStr}` : expectedStr,
      actual,
      url: window.location.href,
      title: document.title,
      rs: document.readyState || 'complete',
      hasBody: !!document.body,
      hasTitleEl: !!document.querySelector('title'),
      message: passed ? '' : `expect(page).${NEGATE ? 'not.' : ''}${ASSERT.assert}(${JSON.stringify(expectedStr)}) failed`,
    };
  }

  async function __prRtAssertPage(ASSERT, NEGATE, TIMEOUT_MS) {
    const immediate = __prRtAssertPageOnce(ASSERT, NEGATE);
    if (immediate.passed) return immediate;

    return await new Promise((resolve) => {
      let done = false;
      let last = immediate;
      const finish = (r) => {
        if (done) return;
        done = true;
        obs.disconnect();
        window.removeEventListener('popstate', check);
        window.removeEventListener('hashchange', check);
        clearInterval(iv);
        (window.__pr_native ? window.__pr_native.clearTimeout : clearTimeout)(tm);
        resolve(r);
      };
      const check = () => {
        try {
          const r = __prRtAssertPageOnce(ASSERT, NEGATE);
          last = r;
          if (r.passed) finish(r);
        } catch (_) {}
      };
      const obs = new MutationObserver(check);
      if (document.documentElement) {
        obs.observe(document.documentElement, { childList: true, subtree: true, characterData: true });
      }
      window.addEventListener('popstate', check);
      window.addEventListener('hashchange', check);
      const iv = setInterval(check, 60);
      const tm = (window.__pr_native ? window.__pr_native.setTimeout : setTimeout)(() => finish(last), TIMEOUT_MS);
    });
  }

  function __prRtBoundingBoxes(CHAINS) {
    return CHAINS.map(c => {
      const matched = __prEvalChain([document.documentElement], c);
      if (!matched.length || !__prIsVisible(matched[0])) return null;
      const r = __prTopViewportRect(matched[0]);
      return { x: r.left, y: r.top, width: r.width, height: r.height };
    });
  }

  function __prRtAllBoundingBoxes(CHAINS, FULL_PAGE) {
    const sx = FULL_PAGE ? (window.scrollX || 0) : 0;
    const sy = FULL_PAGE ? (window.scrollY || 0) : 0;
    const out = [];
    for (const c of CHAINS) {
      const matched = __prEvalChain([document.documentElement], c);
      for (const el of matched) {
        if (!__prIsVisible(el)) continue;
        const r = __prTopViewportRect(el);
        if (r.width <= 0 || r.height <= 0) continue;
        out.push({ x: r.left + sx, y: r.top + sy, width: r.width, height: r.height });
      }
    }
    return out;
  }

  function __prRtHighlightLocator(CHAIN, LABEL) {
    if (typeof window.__pr_highlight_cleanup === 'function') {
      try { window.__pr_highlight_cleanup(); } catch (_) {}
      window.__pr_highlight_cleanup = null;
    }
    for (const prev of document.querySelectorAll('x-pr-highlight[data-playright-highlight]')) {
      prev.remove();
    }
    const matched = __prEvalChain([document.documentElement], CHAIN);
    const visible = matched.filter((el) => el && el.isConnected && __prIsVisible(el));
    if (visible.length === 0) return 0;

    const host = document.createElement('x-pr-highlight');
    host.setAttribute('data-playright-highlight', 'true');
    host.setAttribute('data-playright-highlight-count', String(visible.length));
    host.setAttribute('data-playright-highlight-label', LABEL);
    host.setAttribute('aria-hidden', 'true');
    host.style.cssText = 'position:fixed;top:0;left:0;width:0;height:0;pointer-events:none;z-index:2147483647;margin:0;padding:0;border:0;';

    const shadow = host.attachShadow({ mode: 'closed' });
    const style = document.createElement('style');
    style.textContent = `
      .pr-hl-box {
        position: fixed;
        box-sizing: border-box;
        pointer-events: none;
        background: rgba(111, 168, 220, 0.45);
        border: 2px solid #2563eb;
        border-radius: 2px;
      }
      .pr-hl-label {
        position: fixed;
        pointer-events: none;
        background: #1e293b;
        color: #f8fafc;
        font: 12px/1.3 ui-monospace, SFMono-Regular, Menlo, monospace;
        padding: 2px 6px;
        border-radius: 3px;
        white-space: nowrap;
        box-shadow: 0 2px 6px rgba(0,0,0,0.25);
      }
    `;
    shadow.appendChild(style);

    const container = document.createElement('div');
    shadow.appendChild(container);

    const render = () => {
      container.textContent = '';
      const rects = [];
      for (const el of visible) {
        if (!el.isConnected || !__prIsVisible(el)) continue;
        const r = __prTopViewportRect(el);
        if (r.width > 0 && r.height > 0) rects.push(r);
      }
      for (const r of rects) {
        const box = document.createElement('div');
        box.className = 'pr-hl-box';
        box.style.left = `${r.left}px`;
        box.style.top = `${r.top}px`;
        box.style.width = `${r.width}px`;
        box.style.height = `${r.height}px`;
        container.appendChild(box);
      }
      if (rects.length > 0) {
        const first = rects[0];
        const tag = document.createElement('div');
        tag.className = 'pr-hl-label';
        tag.textContent = rects.length > 1 ? `${LABEL} (${rects.length})` : LABEL;
        const top = first.top >= 26 ? first.top - 24 : first.top + first.height + 4;
        tag.style.left = `${Math.max(4, first.left)}px`;
        tag.style.top = `${Math.max(4, top)}px`;
        container.appendChild(tag);
      }
    };

    render();
    (document.documentElement || document.body).appendChild(host);
    const onUpdate = () => render();
    window.addEventListener('scroll', onUpdate, { capture: true, passive: true });
    window.addEventListener('resize', onUpdate, { passive: true });
    window.__pr_highlight_cleanup = () => {
      window.removeEventListener('scroll', onUpdate, { capture: true });
      window.removeEventListener('resize', onUpdate);
      host.remove();
    };
    return visible.length;
  }

  function __prRtExtractResilientSelector(el, fallbackCss) {
"#,
    extract_resilient_selector_body_js!(),
    r#"
  }

  function __prRtQueryChainFirst(CHAIN) {
    const matched = __prEvalChain([document.documentElement], CHAIN);
    return matched.length > 0 ? matched[0] : null;
  }

  function __prRtQueryChainAll(CHAIN) {
    return __prEvalChain([document.documentElement], CHAIN);
  }

  async function __prRtWaitForEvaluateTarget(CHAIN, TIMEOUT_MS) {
    const checkOnce = () => {
      const matched = __prEvalChain([document.documentElement], CHAIN);
      if (matched.length === 0) return { not_found: true };
      if (matched.length > 1) return { strict_violation: true, count: matched.length, previews: matched.slice(0, 3).map(__prDescribeEl) };
      window.__pr_eval_target = matched[0];
      return { ok: true };
    };
    const immediate = checkOnce();
    if (immediate.ok || TIMEOUT_MS <= 0) return immediate;
    return await new Promise((resolve) => {
      let done = false;
      let last = immediate;
      const finish = (v) => {
        if (done) return;
        done = true;
        deepObs.disconnect();
        clearInterval(iv);
        clearTimeout(tm);
        resolve(v);
      };
      const check = () => {
        if (done) return;
        try {
          const res = checkOnce();
          last = res;
          if (res.ok) finish(res);
        } catch (_) {}
      };
      const deepObs = __prObserveDeepDom(check);
      const iv = setInterval(() => { deepObs.rescan(); check(); }, 60);
      const tm = setTimeout(() => finish(last.strict_violation ? last : { not_found: true }), TIMEOUT_MS);
    });
  }

  function __prRtCollectEvaluateAllTargets(CHAIN) {
    const matched = __prEvalChain([document.documentElement], CHAIN);
    window.__pr_eval_targets = matched;
    return { count: matched.length };
  }

  Object.defineProperty(globalThis, '__prLocatorRuntime', {
    value: Object.freeze({
      v: 3,
      resolveStrict: __prRtResolveStrict,
      queryLocator: __prRtQueryLocator,
      assertLocator: __prRtAssertLocator,
      assertPageOnce: __prRtAssertPageOnce,
      assertPage: __prRtAssertPage,
      boundingBoxes: __prRtBoundingBoxes,
      allBoundingBoxes: __prRtAllBoundingBoxes,
      highlightLocator: __prRtHighlightLocator,
      extractResilientSelector: __prRtExtractResilientSelector,
      queryChainFirst: __prRtQueryChainFirst,
      queryChainAll: __prRtQueryChainAll,
      waitForEvaluateTarget: __prRtWaitForEvaluateTarget,
      collectEvaluateAllTargets: __prRtCollectEvaluateAllTargets,
    }),
    configurable: true,
    enumerable: false,
    writable: false,
  });
  return true;
})()"#
);

pub fn build_resolve_strict_locator_js(
    chain: &LocatorChain,
    mode: LocatorMode,
    timeout_ms: u64,
    position: Option<(f64, f64)>,
) -> String {
    build_resolve_strict_locator_js_inner(chain, mode, timeout_ms, false, position)
}

/// Single-shot strict locator resolution that avoids in-page `setTimeout` / `requestAnimationFrame` /
/// `MutationObserver`, used when page scripts are disabled (`javaScriptEnabled: false`).
pub fn build_resolve_strict_locator_sync_js(
    chain: &LocatorChain,
    mode: LocatorMode,
    position: Option<(f64, f64)>,
) -> String {
    build_resolve_strict_locator_js_inner(chain, mode, 0, true, position)
}

fn build_resolve_strict_locator_js_inner(
    chain: &LocatorChain,
    mode: LocatorMode,
    timeout_ms: u64,
    skip_frame_wait: bool,
    position: Option<(f64, f64)>,
) -> String {
    let chain_json = json!(chain);
    let force = matches!(mode, LocatorMode::Pointer { force: true });
    let hover = matches!(mode, LocatorMode::Hover);
    let keyboard = matches!(mode, LocatorMode::Keyboard);
    let attached = matches!(mode, LocatorMode::Attached);
    let pos_json = match position {
        Some((x, y)) => json!({ "x": x, "y": y }).to_string(),
        None => "null".to_string(),
    };
    format!(
        "(() => {{ const rt = globalThis.__prLocatorRuntime; return (!rt || rt.v !== {LOCATOR_RUNTIME_VERSION}) ? \"{LOCATOR_RUNTIME_SENTINEL}\" : rt.resolveStrict({chain_json}, {force}, {hover}, {keyboard}, {attached}, {timeout_ms}, {skip_frame_wait}, {pos_json}); }})()"
    )
}

pub fn build_query_locator_js(
    chain: Option<&LocatorChain>,
    query: &LocatorQueryKind,
    timeout_ms: u64,
) -> String {
    let chain_json = json!(chain);
    // User functions (`locator.evaluate` / `locator.evaluateAll`) run in the page's main world
    // so they see the page's own globals and prototypes without leaking `__prLocatorRuntime` into
    // the main world, and splice the function source directly so strict-CSP pages still work.
    match query {
        LocatorQueryKind::Evaluate { expression, arg } => {
            let user_fn = format!("({expression})");
            let user_arg = json!(arg);
            format!(
                r#"(async () => {{
  {LOCATOR_RUNTIME_CORE}
  const CHAIN = {chain_json};
  const TIMEOUT_MS = {timeout_ms};
  const USER_ARG = {user_arg};
  const __prSettle = async (res) => {{
    if (!res || !res.ok || !res.pending) return res;
    try {{
      const v = await res.pending;
      return {{ ok: true, value: v === undefined ? {{ __pr_undef: 1 }} : {{ __pr_val: v }} }};
    }} catch (e) {{
      return {{ ok: true, value: {{ __pr_eval_error: String((e && e.message) || e) }} }};
    }}
  }};
  const __prCallUser = (target) => {{
    try {{
      const USER_FN = {user_fn};
      return {{ ok: true, pending: Promise.resolve(USER_FN(target, USER_ARG === null ? undefined : USER_ARG)) }};
    }} catch (e) {{
      return {{ ok: true, value: {{ __pr_eval_error: String((e && e.message) || e) }} }};
    }}
  }};
  const evalImmediate = () => {{
    const matched = __prEvalChain([document.documentElement], CHAIN);
    if (matched.length === 0) return {{ not_found: true }};
    if (matched.length > 1) return {{ strict_violation: true, count: matched.length, previews: matched.slice(0, 3).map(__prDescribeEl) }};
    return __prCallUser(matched[0]);
  }};
  const immediate = evalImmediate();
  if (immediate.ok || TIMEOUT_MS <= 0) {{
    return await __prSettle(immediate);
  }}
  return await __prSettle(await new Promise((resolve) => {{
    let done = false;
    let last = immediate;
    const finish = (v) => {{
      if (done) return;
      done = true;
      deepObs.disconnect();
      clearInterval(iv);
      clearTimeout(tm);
      resolve(v);
    }};
    const check = () => {{
      if (done) return;
      try {{
        const res = evalImmediate();
        last = res;
        if (res.ok) finish(res);
      }} catch (_) {{}}
    }};
    const deepObs = __prObserveDeepDom(check);
    const iv = setInterval(() => {{ deepObs.rescan(); check(); }}, 60);
    const tm = setTimeout(() => finish(last.strict_violation ? last : {{ not_found: true }}), TIMEOUT_MS);
  }}));
}})()"#
            )
        }
        LocatorQueryKind::EvaluateAll { expression, arg } => {
            let user_fn = format!("({expression})");
            let user_arg = json!(arg);
            format!(
                r#"(async () => {{
  {LOCATOR_RUNTIME_CORE}
  const CHAIN = {chain_json};
  const USER_ARG = {user_arg};
  try {{
    const USER_FN = {user_fn};
    const v = await Promise.resolve(USER_FN(__prEvalChain([document.documentElement], CHAIN), USER_ARG === null ? undefined : USER_ARG));
    return {{ ok: true, value: v === undefined ? {{ __pr_undef: 1 }} : {{ __pr_val: v }} }};
  }} catch (e) {{
    return {{ ok: true, value: {{ __pr_eval_error: String((e && e.message) || e) }} }};
  }}
}})()"#
            )
        }
        other => {
            let query_json = json!(other);
            format!(
                "(() => {{ const rt = globalThis.__prLocatorRuntime; return (!rt || rt.v !== {LOCATOR_RUNTIME_VERSION}) ? \"{LOCATOR_RUNTIME_SENTINEL}\" : rt.queryLocator({chain_json}, {query_json}, {timeout_ms}); }})()"
            )
        }
    }
}

pub fn build_assert_locator_js(
    chain: &LocatorChain,
    assertion: &LocatorAssertionKind,
    negate: bool,
    timeout_ms: u64,
) -> String {
    let chain_json = json!(chain);
    let assert_json = json!(assertion);
    format!(
        "(() => {{ const rt = globalThis.__prLocatorRuntime; return (!rt || rt.v !== {LOCATOR_RUNTIME_VERSION}) ? \"{LOCATOR_RUNTIME_SENTINEL}\" : rt.assertLocator({chain_json}, {assert_json}, {negate}, {timeout_ms}); }})()"
    )
}

pub fn build_assert_page_once_js(assertion: &PageAssertionKind, negate: bool) -> String {
    let assert_json = json!(assertion);
    format!(
        "(() => {{ const rt = globalThis.__prLocatorRuntime; return (!rt || rt.v !== {LOCATOR_RUNTIME_VERSION}) ? \"{LOCATOR_RUNTIME_SENTINEL}\" : rt.assertPageOnce({assert_json}, {negate}); }})()"
    )
}

pub fn build_assert_page_js(
    assertion: &PageAssertionKind,
    negate: bool,
    timeout_ms: u64,
) -> String {
    let assert_json = json!(assertion);
    format!(
        "(() => {{ const rt = globalThis.__prLocatorRuntime; return (!rt || rt.v !== {LOCATOR_RUNTIME_VERSION}) ? \"{LOCATOR_RUNTIME_SENTINEL}\" : rt.assertPage({assert_json}, {negate}, {timeout_ms}); }})()"
    )
}

pub fn build_bounding_boxes_js(chains: &[LocatorChain]) -> String {
    let chains_json = json!(chains);
    format!(
        "(() => {{ const rt = globalThis.__prLocatorRuntime; return (!rt || rt.v !== {LOCATOR_RUNTIME_VERSION}) ? \"{LOCATOR_RUNTIME_SENTINEL}\" : rt.boundingBoxes({chains_json}); }})()"
    )
}

/// Evaluates `chain` against the page and draws a non-intrusive visual highlight overlay
/// over every visible matching element (replacing any previous highlight). Uses a closed
/// shadow root on `<x-pr-highlight data-playright-highlight="true" aria-hidden="true">` so
/// the overlay never interferes with DOM/ARIA queries or pointer events.
pub fn build_highlight_locator_js(chain: &LocatorChain, label: &str) -> String {
    let chain_json = json!(chain);
    let label_json = json!(label);
    format!(
        "(() => {{ const rt = globalThis.__prLocatorRuntime; return (!rt || rt.v !== {LOCATOR_RUNTIME_VERSION}) ? \"{LOCATOR_RUNTIME_SENTINEL}\" : rt.highlightLocator({chain_json}, {label_json}); }})()"
    )
}

/// Returns bounding boxes for every visible element matching any chain in `chains`.
/// When `full_page` is true, boxes are shifted by `(window.scrollX, window.scrollY)`
/// so they align with a full-document capture.
pub fn build_all_bounding_boxes_js(chains: &[LocatorChain], full_page: bool) -> String {
    let chains_json = json!(chains);
    format!(
        "(() => {{ const rt = globalThis.__prLocatorRuntime; return (!rt || rt.v !== {LOCATOR_RUNTIME_VERSION}) ? \"{LOCATOR_RUNTIME_SENTINEL}\" : rt.allBoundingBoxes({chains_json}, {full_page}); }})()"
    )
}

/// `function(fallbackCss)` called with `this` = the element: the Playwright locator a spec export
/// writes for it. Candidates are built from the same role, name and label model the locator
/// engine uses, and a candidate is kept only when replaying it through the engine yields exactly
/// this element, so an exported spec resolves the same way under PlayRight and Playwright.
pub fn extract_resilient_selector_fn_js() -> &'static str {
    static JS: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!(
            "function(fallbackCss) {{\n  const rt = globalThis.__prLocatorRuntime;\n  if (rt && rt.v === {LOCATOR_RUNTIME_VERSION} && typeof rt.extractResilientSelector === 'function') {{\n    return rt.extractResilientSelector(this, fallbackCss);\n  }}\n{LOCATOR_RUNTIME_CORE}\n  const __prSecretFieldFn = {};\n  const el = this;\n{}\n}}",
            crate::secret_field_fn_js!(),
            extract_resilient_selector_body_js!()
        )
    });
    JS.as_str()
}

/// Compact `Runtime.callFunctionOn` stub for `extractResilientSelector` in the `"playright"`
/// isolated world (~180 bytes instead of 65 KB), returning `LOCATOR_RUNTIME_SENTINEL` if not installed.
pub const EXTRACT_RESILIENT_SELECTOR_STUB_FN_JS: &str = r#"function(fallbackCss) {
  const rt = globalThis.__prLocatorRuntime;
  if (!rt || rt.v !== 3 || typeof rt.extractResilientSelector !== 'function') return "__PR_NEEDS_RUNTIME__";
  return rt.extractResilientSelector(this, fallbackCss);
}"#;

/// Compact `"playright"`-world stub returning the first DOM Element matching `chain` (or `null`),
/// or `LOCATOR_RUNTIME_SENTINEL` if the runtime is not yet installed.
pub fn build_query_chain_first_stub_js(chain: &LocatorChain) -> String {
    let chain_json = json!(chain);
    format!(
        "(() => {{ const rt = globalThis.__prLocatorRuntime; return (!rt || rt.v !== {LOCATOR_RUNTIME_VERSION}) ? \"{LOCATOR_RUNTIME_SENTINEL}\" : rt.queryChainFirst({chain_json}); }})()"
    )
}

/// Compact `"playright"`-world stub returning all DOM Elements matching `chain` as a JS Array,
/// or `LOCATOR_RUNTIME_SENTINEL` if the runtime is not yet installed.
pub fn build_query_chain_all_stub_js(chain: &LocatorChain) -> String {
    let chain_json = json!(chain);
    format!(
        "(() => {{ const rt = globalThis.__prLocatorRuntime; return (!rt || rt.v !== {LOCATOR_RUNTIME_VERSION}) ? \"{LOCATOR_RUNTIME_SENTINEL}\" : rt.queryChainAll({chain_json}); }})()"
    )
}

/// Compact `"playright"`-world stub that waits up to `timeout_ms` for a strict single element
/// matching `chain`, storing it on `window.__pr_eval_target` so CDP can bridge it to the main
/// world without transmitting 65 KB of locator runtime JS.
pub fn build_wait_for_evaluate_target_stub_js(chain: &LocatorChain, timeout_ms: u64) -> String {
    let chain_json = json!(chain);
    format!(
        "(() => {{ const rt = globalThis.__prLocatorRuntime; return (!rt || rt.v !== {LOCATOR_RUNTIME_VERSION}) ? \"{LOCATOR_RUNTIME_SENTINEL}\" : rt.waitForEvaluateTarget({chain_json}, {timeout_ms}); }})()"
    )
}

/// Compact `"playright"`-world stub that evaluates `chain` and stores all matching elements on
/// `window.__pr_eval_targets`, returning `{ count }`.
pub fn build_collect_evaluate_all_targets_stub_js(chain: &LocatorChain) -> String {
    let chain_json = json!(chain);
    format!(
        "(() => {{ const rt = globalThis.__prLocatorRuntime; return (!rt || rt.v !== {LOCATOR_RUNTIME_VERSION}) ? \"{LOCATOR_RUNTIME_SENTINEL}\" : rt.collectEvaluateAllTargets({chain_json}); }})()"
    )
}

/// Evaluates `chain` and returns the first matching DOM Element (or `null`), as a live DOM node
/// for `locator.elementHandle()`.
pub fn build_query_chain_first_js(chain: &LocatorChain) -> String {
    let chain_json = json!(chain);
    format!(
        r#"(() => {{
  {LOCATOR_RUNTIME_CORE}
  const matched = __prEvalChain([document.documentElement], {chain_json});
  return matched.length > 0 ? matched[0] : null;
}})()"#
    )
}

/// Evaluates `chain` and returns all matching DOM Elements as a JS Array for `locator.elementHandles()`.
pub fn build_query_chain_all_js(chain: &LocatorChain) -> String {
    let chain_json = json!(chain);
    format!(
        r#"(() => {{
  {LOCATOR_RUNTIME_CORE}
  return __prEvalChain([document.documentElement], {chain_json});
}})()"#
    )
}

/// Shared JS helper body that resolves a Playwright selector string (`css=`, `xpath=`, `//`, `..`,
/// `text=`, `id=`, `data-testid=`, or plain CSS) relative to `root` (`document` or an Element).
const QUERY_SELECTOR_HELPER_JS: &str = r#"
  const __prQuerySel = (root, raw, all) => {
    const doc = root.nodeType === 9 ? root : (root.ownerDocument || document);
    const s = String(raw || '').trim();
    if (!s) return all ? [] : null;
    if (s.startsWith('xpath=') || s.startsWith('//') || s.startsWith('..')) {
      const expr = s.startsWith('xpath=') ? s.slice(6) : s;
      const snap = doc.evaluate(expr, root, null, XPathResult.ORDERED_NODE_SNAPSHOT_TYPE, null);
      if (!all) {
        for (let i = 0; i < snap.snapshotLength; i++) {
          const n = snap.snapshotItem(i);
          if (n && n.nodeType === 1) return n;
        }
        return null;
      }
      const out = [];
      for (let i = 0; i < snap.snapshotLength; i++) {
        const n = snap.snapshotItem(i);
        if (n && n.nodeType === 1) out.push(n);
      }
      return out;
    }
    if (s.startsWith('text=')) {
      let needle = s.slice(5);
      let exact = false;
      if ((needle.startsWith('"') && needle.endsWith('"')) || (needle.startsWith("'") && needle.endsWith("'"))) {
        needle = needle.slice(1, -1);
        exact = true;
      }
      const norm = (t) => String(t || '').replace(/\s+/g, ' ').trim();
      const target = norm(needle);
      const lower = target.toLowerCase();
      const candidates = root.querySelectorAll ? Array.from(root.querySelectorAll('*')) : [];
      const matches = [];
      for (const el of candidates) {
        if (el.tagName === 'SCRIPT' || el.tagName === 'STYLE' || el.tagName === 'NOSCRIPT') continue;
        const txt = norm(el.innerText || el.textContent || '');
        const ok = exact ? txt === target : txt.toLowerCase().includes(lower);
        if (ok) {
          // Prefer deepest matching element
          const hasChildMatch = Array.from(el.children).some((c) => {
            const ct = norm(c.innerText || c.textContent || '');
            return exact ? ct === target : ct.toLowerCase().includes(lower);
          });
          if (!hasChildMatch) {
            if (!all) return el;
            matches.push(el);
          }
        }
      }
      return all ? matches : null;
    }
    let css = s;
    if (s.startsWith('css=')) {
      css = s.slice(4);
    } else if (s.startsWith('id=')) {
      const id = s.slice(3).replace(/^["']|["']$/g, '');
      css = `[id=${JSON.stringify(id)}]`;
    } else if (s.startsWith('data-testid=')) {
      const val = s.slice(12).replace(/^["']|["']$/g, '');
      css = `[data-testid=${JSON.stringify(val)}]`;
    }
    return all ? Array.from(root.querySelectorAll(css)) : root.querySelector(css);
  };
"#;

/// Queries `document` for a selector (CSS, `xpath=`, `text=`, `id=`, `data-testid=`), returning
/// either the first DOM Element (or `null`) when `all == false`, or an Array of Elements when `all == true`.
pub fn build_query_selector_js(selector: &str, all: bool) -> String {
    let sel_json = json!(selector);
    let all_str = if all { "true" } else { "false" };
    format!(
        "(() => {{\n{QUERY_SELECTOR_HELPER_JS}\n  return __prQuerySel(document, {sel_json}, {all_str});\n}})()"
    )
}

/// Returns a `function() { ... }` declaration for `CallOnHandle` that queries `this` (a parent
/// DOM Element) for `selector`, returning either the first matching Element (or `null`) or an Array.
pub fn build_query_selector_on_this_fn(selector: &str, all: bool) -> String {
    let sel_json = json!(selector);
    let all_str = if all { "true" } else { "false" };
    format!(
        "function() {{\n{QUERY_SELECTOR_HELPER_JS}\n  return __prQuerySel(this, {sel_json}, {all_str});\n}}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use playright_protocol::{LocatorStep, StringMatcher};
    use std::process::Command;

    #[test]
    fn compact_step_scripts_cut_payload_by_over_99_percent_and_embed_params() {
        let chain = LocatorChain {
            steps: vec![LocatorStep::Css { selector: "#field".into() }],
        };

        let resolve_js = build_resolve_strict_locator_js(
            &chain,
            LocatorMode::Pointer { force: false },
            5000,
            None,
        );
        let query_js = build_query_locator_js(
            Some(&chain),
            &LocatorQueryKind::TextContent,
            5000,
        );
        let role_js = build_assert_locator_js(
            &chain,
            &LocatorAssertionKind::ToHaveRole { role: "textbox".into() },
            false,
            1000,
        );
        let err_js = build_assert_locator_js(
            &chain,
            &LocatorAssertionKind::ToHaveAccessibleErrorMessage {
                expected: StringMatcher::Exact { value: "Required".into() },
                ignore_case: true,
            },
            true,
            500,
        );
        let page_js = build_assert_page_once_js(
            &PageAssertionKind::ToHaveTitle {
                expected: StringMatcher::Exact { value: "Home".into() },
            },
            false,
        );
        let boxes_js = build_bounding_boxes_js(std::slice::from_ref(&chain));
        let highlight_js = build_highlight_locator_js(&chain, "locator(\"#field\")");

        // Pre-installed runtime holds the ~65KB+ core & ARIA snapshot engine once.
        assert!(LOCATOR_RUNTIME_INSTALL_JS.len() > 60_000);
        assert!(LOCATOR_RUNTIME_INSTALL_JS.contains("case 'to_have_role':"));
        assert!(LOCATOR_RUNTIME_INSTALL_JS.contains("function __prAccErrorMessage(el)"));
        assert!(LOCATOR_RUNTIME_INSTALL_JS.contains("x-pr-highlight"));
        assert!(LOCATOR_RUNTIME_INSTALL_JS.contains("attachShadow({ mode: 'closed' })"));

        // Every per-step script is now ~200-400 bytes (< 500B, >99% reduction from ~68KB).
        for (name, script) in [
            ("resolve_strict", &resolve_js),
            ("query_locator", &query_js),
            ("assert_role", &role_js),
            ("assert_err_msg", &err_js),
            ("assert_page_once", &page_js),
            ("bounding_boxes", &boxes_js),
            ("highlight_locator", &highlight_js),
        ] {
            assert!(
                script.len() < 500,
                "{name} expected < 500 bytes, got {} bytes: {script}",
                script.len()
            );
            assert!(script.contains(LOCATOR_RUNTIME_SENTINEL), "{name} missing sentinel");
        }

        assert!(role_js.contains(r#""assert":"to_have_role""#));
        assert!(role_js.contains(r#""role":"textbox""#));
        assert!(err_js.contains(r#""assert":"to_have_accessible_error_message""#));
        assert!(highlight_js.contains(r##""selector":"#field""##));
    }

    #[test]
    fn sentinel_fallback_and_shadow_dom_mutation_observer_wakeups_and_cleanup() {
        let chain = LocatorChain {
            steps: vec![LocatorStep::Css { selector: "x-panel .status".into() }],
        };
        let query_js = build_query_locator_js(
            Some(&chain),
            &LocatorQueryKind::TextContent,
            2000,
        );
        let assert_js = build_assert_locator_js(
            &chain,
            &LocatorAssertionKind::ToHaveText {
                expected: vec![StringMatcher::Exact { value: "Ready!".into() }],
                ignore_case: false,
                use_inner_text: false,
                match_all: false,
            },
            false,
            2000,
        );
        let timeout_chain = LocatorChain {
            steps: vec![LocatorStep::Css { selector: "x-panel .never-appears".into() }],
        };
        let timeout_query_js = build_query_locator_js(
            Some(&timeout_chain),
            &LocatorQueryKind::TextContent,
            40,
        );

        let harness = format!(
            r#"(async () => {{
  let activeObservers = 0;
  let totalObserversCreated = 0;
  class FakeMutationObserver {{
    constructor(cb) {{
      this.cb = cb;
      this.targets = [];
      this.connected = false;
    }}
    observe(target) {{
      if (!this.connected) {{
        this.connected = true;
        activeObservers++;
        totalObserversCreated++;
      }}
      this.targets.push(target);
      target.__observers = target.__observers || new Set();
      target.__observers.add(this);
    }}
    disconnect() {{
      if (this.connected) {{
        this.connected = false;
        activeObservers--;
      }}
      for (const t of this.targets) {{
        if (t.__observers) t.__observers.delete(this);
      }}
      this.targets = [];
    }}
  }}
  function notifyMutation(target, addedNodes = []) {{
    let cur = target;
    while (cur) {{
      if (cur.__observers) {{
        for (const obs of [...cur.__observers]) {{
          obs.cb([{{ type: addedNodes.length ? 'childList' : 'characterData', target, addedNodes }}]);
        }}
      }}
      cur = cur.parentNode || null;
    }}
  }}

  function makeNode(tag, cls = '', text = '') {{
    const node = {{
      nodeType: 1,
      tagName: tag.toUpperCase(),
      nodeName: tag.toUpperCase(),
      localName: tag.toLowerCase(),
      className: cls,
      textContent: text,
      innerText: text,
      children: [],
      parentNode: null,
      parentElement: null,
      shadowRoot: null,
      ownerDocument: null,
      isConnected: true,
      getAttribute(n) {{ return n === 'class' ? (this.className || null) : null; }},
      hasAttribute(n) {{ return n === 'class' && !!this.className; }},
      getRootNode() {{
        let cur = this;
        while (cur.parentNode) cur = cur.parentNode;
        return cur;
      }},
      compareDocumentPosition(other) {{ return this === other ? 0 : 4; }},
      matches(sel) {{
        const s = sel.trim();
        if (s === 'x-panel') return this.tagName === 'X-PANEL';
        if (s === '.status') return (this.className || '').split(/\s+/).includes('status');
        if (s === '.never-appears') return false;
        return false;
      }},
      querySelectorAll(sel) {{
        const out = [];
        const walk = (n) => {{
          for (const c of n.children || []) {{
            if (sMatch(c, sel)) out.push(c);
            walk(c);
          }}
        }};
        const sMatch = (el, s) => s === '*' ? true : el.matches(s);
        walk(this);
        return out;
      }},
      querySelector(sel) {{ return this.querySelectorAll(sel)[0] || null; }},
      appendChild(child) {{
        child.parentNode = this;
        child.parentElement = this.nodeType === 1 ? this : null;
        child.ownerDocument = this.ownerDocument || document;
        this.children.push(child);
        notifyMutation(this, [child]);
        return child;
      }},
    }};
    return node;
  }}

  function makeShadowRoot(host, doc) {{
    const sr = makeNode('#shadow-root');
    sr.nodeType = 11;
    sr.host = host;
    sr.ownerDocument = doc;
    return sr;
  }}

  const html = makeNode('html');
  const body = makeNode('body');
  const document = {{
    nodeType: 9,
    documentElement: html,
    body,
    readyState: 'complete',
    title: 'Test',
    querySelectorAll: (s) => html.querySelectorAll(s),
    querySelector: (s) => html.querySelector(s),
    createDocumentFragment: () => ({{ querySelector: () => null }}),
  }};
  html.ownerDocument = document;
  html.parentNode = document;
  html.appendChild(body);
  const panel = makeNode('x-panel');
  panel.shadowRoot = makeShadowRoot(panel, document);
  body.appendChild(panel);

  globalThis.MutationObserver = FakeMutationObserver;
  globalThis.document = document;
  globalThis.window = globalThis;
  globalThis.location = {{ href: 'https://example.test/' }};
  globalThis.addEventListener = () => {{}};
  globalThis.removeEventListener = () => {{}};
  globalThis.getComputedStyle = () => ({{ display: 'block', visibility: 'visible' }});

  // 1. Before runtime install, compact scripts MUST return the sentinel cleanly.
  const preSentinel = {query_js};
  if (preSentinel !== '{LOCATOR_RUNTIME_SENTINEL}') {{
    throw new Error('Expected sentinel before install, got: ' + JSON.stringify(preSentinel));
  }}

  // 2. Install runtime (idempotent + non-enumerable).
  const installed1 = {LOCATOR_RUNTIME_INSTALL_JS};
  const installed2 = {LOCATOR_RUNTIME_INSTALL_JS};
  if (installed1 !== true || installed2 !== true) throw new Error('Install not idempotent');
  if (Object.keys(globalThis).includes('__prLocatorRuntime')) {{
    throw new Error('__prLocatorRuntime must be non-enumerable');
  }}

  // 3. Shadow DOM MutationObserver wakeup: mutate inside open ShadowRoot after 5ms and verify
  //    wakeup completes well before the 60ms/80ms fallback setInterval!
  const t0 = Date.now();
  setTimeout(() => {{
    const statusEl = makeNode('span', 'status', 'Pending');
    panel.shadowRoot.appendChild(statusEl);
    setTimeout(() => {{
      statusEl.textContent = 'Ready!';
      statusEl.innerText = 'Ready!';
      notifyMutation(statusEl);
    }}, 3);
  }}, 4);

  const assertRes = await {assert_js};
  const elapsed = Date.now() - t0;
  if (!assertRes || !assertRes.passed) {{
    throw new Error('Shadow DOM assertion did not pass: ' + JSON.stringify(assertRes));
  }}
  if (elapsed >= 55) {{
    throw new Error('Expected instant ShadowRoot MutationObserver wakeup (<55ms), took ' + elapsed + 'ms');
  }}
  if (activeObservers !== 0) {{
    throw new Error('Leaked active observers after match: ' + activeObservers);
  }}
  if (totalObserversCreated < 2) {{
    throw new Error('Expected observers on both documentElement and open ShadowRoot, created: ' + totalObserversCreated);
  }}

  // 4. Verify observer cleanup on timeout as well (zero leaked observers).
  const timeoutRes = await {timeout_query_js};
  if (!timeoutRes || !timeoutRes.not_found) {{
    throw new Error('Expected not_found on timeout, got: ' + JSON.stringify(timeoutRes));
  }}
  if (activeObservers !== 0) {{
    throw new Error('Leaked active observers after timeout: ' + activeObservers);
  }}
  console.log('OK');
}})().catch((e) => {{ console.error(e); process.exit(1); }});"#
        );

        let mut child = Command::new("node")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("node must be available to run locator_js runtime tests");
        {
            use std::io::Write as _;
            let mut stdin = child.stdin.take().expect("node stdin");
            stdin
                .write_all(harness.as_bytes())
                .expect("write harness to node stdin");
        }
        let output = child
            .wait_with_output()
            .expect("wait for node locator_js runtime harness");
        assert!(
            output.status.success(),
            "node harness failed: stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "OK");
    }

    #[test]
    fn handle_and_evaluate_stubs_are_compact() {
        let chain = LocatorChain {
            steps: vec![LocatorStep::Css { selector: "#target".into() }],
        };
        let q1 = build_query_chain_first_stub_js(&chain);
        let qa = build_query_chain_all_stub_js(&chain);
        let we = build_wait_for_evaluate_target_stub_js(&chain, 5000);
        let ce = build_collect_evaluate_all_targets_stub_js(&chain);
        assert!(q1.len() < 260, "q1 len {}", q1.len());
        assert!(qa.len() < 260, "qa len {}", qa.len());
        assert!(we.len() < 280, "we len {}", we.len());
        assert!(ce.len() < 280, "ce len {}", ce.len());
        assert!(EXTRACT_RESILIENT_SELECTOR_STUB_FN_JS.len() < 260);
        assert!(EXTRACT_RESILIENT_SELECTOR_STUB_FN_JS.contains(&format!("rt.v !== {LOCATOR_RUNTIME_VERSION}")));
        assert!(LOCATOR_RUNTIME_INSTALL_JS.contains(&format!("v: {LOCATOR_RUNTIME_VERSION},")));
        assert!(q1.contains(LOCATOR_RUNTIME_SENTINEL));
        assert!(we.contains(LOCATOR_RUNTIME_SENTINEL));
    }
}
