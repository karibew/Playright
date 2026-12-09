use playright_protocol::{
    LocatorAssertionKind, LocatorChain, LocatorQueryKind, PageAssertionKind,
};
use serde_json::json;

/// Shared locator runtime engine evaluated inside page context.
const LOCATOR_RUNTIME_CORE: &str = r#"
function __prNormWs(s) {
  return String(s ?? '').replace(/\s+/g, ' ').trim();
}

function __prMatches(actual, matcher, defaultExact, ignoreCase = false) {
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
    let flags = (matcher.flags || '').replace(/g/g, '');
    if (ignoreCase && !flags.includes('i')) flags += 'i';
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

function __prGetRole(el) {
  const explicit = (el.getAttribute('role') || '').trim().toLowerCase().split(/\s+/)[0];
  if (explicit) return explicit;
  const tag = el.tagName;
  if (tag === 'A' && el.hasAttribute('href')) return 'link';
  if (tag === 'BUTTON' || tag === 'SUMMARY') return 'button';
  if (/^H[1-6]$/.test(tag)) return 'heading';
  if (tag === 'IMG') return 'img';
  if (tag === 'TEXTAREA') return 'textbox';
  if (tag === 'SELECT') return 'combobox';
  if (tag === 'OPTION') return 'option';
  if (tag === 'DIALOG') return 'dialog';
  if (tag === 'NAV') return 'navigation';
  if (tag === 'MAIN') return 'main';
  if (tag === 'HEADER') return 'banner';
  if (tag === 'FOOTER') return 'contentinfo';
  if (tag === 'UL' || tag === 'OL') return 'list';
  if (tag === 'LI') return 'listitem';
  if (tag === 'TR') return 'row';
  if (tag === 'TD') return 'cell';
  if (tag === 'TH') return 'columnheader';
  if (tag === 'INPUT') {
    const t = (el.getAttribute('type') || 'text').toLowerCase();
    if (t === 'checkbox') return 'checkbox';
    if (t === 'radio') return 'radio';
    if (t === 'submit' || t === 'button' || t === 'reset') return 'button';
    if (t === 'search') return 'searchbox';
    if (t === 'hidden') return '';
    return 'textbox';
  }
  return '';
}

function __prAccessibleName(el) {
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

function __prIsVisible(el) {
  if (!el || !el.isConnected) return false;
  const win = el.ownerDocument?.defaultView || window;
  const style = win.getComputedStyle(el);
  if (style.display === 'none' || style.visibility === 'hidden' || parseFloat(style.opacity) === 0) return false;
  const r = el.getBoundingClientRect();
  if (!(r.width > 0 && r.height > 0)) return false;
  let doc = el.ownerDocument;
  while (doc && doc.defaultView && doc.defaultView.frameElement) {
    const frEl = doc.defaultView.frameElement;
    const pWin = frEl.ownerDocument?.defaultView || window;
    const fStyle = pWin.getComputedStyle(frEl);
    if (fStyle.display === 'none' || fStyle.visibility === 'hidden' || parseFloat(fStyle.opacity) === 0) return false;
    const fr = frEl.getBoundingClientRect();
    if (!(fr.width > 0 && fr.height > 0)) return false;
    doc = frEl.ownerDocument;
  }
  return true;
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

function __prIsEnabled(el) {
  return !(el.disabled || el.getAttribute('aria-disabled') === 'true');
}

function __prIsChecked(el) {
  if (typeof el.checked === 'boolean') return el.checked;
  return el.getAttribute('aria-checked') === 'true';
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
      const out = [];
      for (const r of roots) {
        const doc = r.ownerDocument || document;
        const host = r === doc.documentElement ? doc : r;
        try {
          host.querySelectorAll(step.selector).forEach(el => out.push(el));
        } catch (_) {}
        for (const node of __prAllElements(r, true)) {
          if (node.shadowRoot) {
            try {
              node.shadowRoot.querySelectorAll(step.selector).forEach(el => out.push(el));
            } catch (_) {}
          }
        }
      }
      return dedup(out);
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
      const targetRole = step.role.toLowerCase();
      return candidatesFromRoots(roots).filter(el => {
        if (__prGetRole(el) !== targetRole) return false;
        if (step.level !== null && step.level !== undefined) {
          const lvl = el.getAttribute('aria-level')
            ? parseInt(el.getAttribute('aria-level'), 10)
            : (/^H([1-6])$/.test(el.tagName) ? parseInt(el.tagName[1], 10) : null);
          if (lvl !== step.level) return false;
        }
        if (step.checked !== null && step.checked !== undefined) {
          if (__prIsChecked(el) !== step.checked) return false;
        }
        if (step.disabled !== null && step.disabled !== undefined) {
          if ((!__prIsEnabled(el)) !== step.disabled) return false;
        }
        if (step.name) {
          if (!__prMatches(__prAccessibleName(el), step.name, !!step.exact, !step.exact)) return false;
        }
        return true;
      });
    }
    case 'text': {
      const all = candidatesFromRoots(roots);
      const matching = all.filter(el => {
        if (['SCRIPT', 'STYLE', 'NOSCRIPT'].includes(el.tagName)) return false;
        return __prMatches(el.innerText || el.textContent || '', step.matcher, !!step.exact, !step.exact);
      });
      // Leaf-most filter: omit ancestor if a composed/Shadow DOM descendant also matches
      return matching.filter(el => !matching.some(other => other !== el && __prComposedContains(el, other)));
    }
    case 'label': {
      const all = candidatesFromRoots(roots);
      const out = [];
      for (const el of all) {
        if (!['INPUT', 'SELECT', 'TEXTAREA'].includes(el.tagName) && !el.hasAttribute('role')) continue;
        let lblText = el.getAttribute('aria-label') || '';
        if (!lblText) lblText = __prFindLabelTextFor(el);
        if (!lblText) {
          const cl = el.closest('label');
          if (cl) {
            const clone = cl.cloneNode(true);
            clone.querySelectorAll('input,select,textarea').forEach(n => n.remove());
            lblText = clone.innerText || '';
          }
        }
        if (lblText && __prMatches(lblText, step.matcher, !!step.exact, !step.exact)) out.push(el);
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
      return candidatesFromRoots(roots).filter(el => {
        const tid = el.getAttribute('data-testid');
        return tid !== null && __prMatches(tid, step.matcher, true, false);
      });
    }
    case 'filter': {
      return roots.filter(el => {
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
"#;

pub fn build_resolve_strict_locator_js(
    chain: &LocatorChain,
    force: bool,
    timeout_ms: u64,
) -> String {
    let chain_json = json!(chain);
    format!(
        r#"(async () => {{
  {LOCATOR_RUNTIME_CORE}
  const CHAIN = {chain_json};
  const FORCE = {force};
  const TIMEOUT_MS = {timeout_ms};
  const nextFrame = () => new Promise(resolve => {{
    let done = false;
    const finish = () => {{ if (!done) {{ done = true; resolve(); }} }};
    const id = setTimeout(finish, 34);
    if (typeof requestAnimationFrame === 'function') {{
      requestAnimationFrame(() => {{ clearTimeout(id); finish(); }});
    }}
  }});

  async function probeOnce() {{
    const matched = __prEvalChain([document.documentElement], CHAIN);
    if (matched.length === 0) return {{ status: 'not_found' }};
    if (matched.length > 1) {{
      return {{
        status: 'strict_violation',
        count: matched.length,
        previews: matched.slice(0, 3).map(__prDescribeEl),
      }};
    }}
    const el = matched[0];
    if (!el.isConnected) return {{ status: 'not_found' }};
    __prScrollIntoViewChain(el);
    if (!__prIsVisible(el)) return {{ status: 'not_visible' }};
    if (!FORCE) {{
      await nextFrame();
      const r1 = __prTopViewportRect(el);
      await nextFrame();
      const r2 = __prTopViewportRect(el);
      if (!el.isConnected) return {{ status: 'not_found' }};
      if (r2.width <= 0 || r2.height <= 0 || !__prIsVisible(el)) return {{ status: 'not_visible' }};
      if (
        Math.abs(r1.left - r2.left) > 1.0 ||
        Math.abs(r1.top - r2.top) > 1.0 ||
        Math.abs(r1.width - r2.width) > 1.0 ||
        Math.abs(r1.height - r2.height) > 1.0
      ) {{
        return {{ status: 'not_stable' }};
      }}
      if (!__prIsEnabled(el)) return {{ status: 'disabled' }};

      const hL = r2.visR > r2.visL ? r2.visL : r2.left;
      const hT = r2.visB > r2.visT ? r2.visT : r2.top;
      const hW = r2.visR > r2.visL ? (r2.visR - r2.visL) : r2.width;
      const hH = r2.visB > r2.visT ? (r2.visB - r2.visT) : r2.height;
      const points = [
        [hL + hW * 0.5, hT + hH * 0.5],
        [hL + hW * 0.25, hT + hH * 0.5],
        [hL + hW * 0.75, hT + hH * 0.5],
        [hL + hW * 0.5, hT + hH * 0.25],
        [hL + hW * 0.5, hT + hH * 0.75],
      ];
      let lastBlocker = 'outside viewport';
      let readyPt = null;
      for (const [px, py] of points) {{
        if (px < 0 || py < 0 || px > window.innerWidth || py > window.innerHeight) continue;
        const hit = __prDeepElementFromPoint(px, py);
        if (hit && (hit === el || __prComposedContains(el, hit) || __prComposedContains(hit, el))) {{
          readyPt = {{ x: px, y: py }};
          break;
        }}
        if (hit) lastBlocker = __prDescribeEl(hit);
      }}
      if (!readyPt) {{
        return {{ status: 'obscured', blocker: lastBlocker }};
      }}
      window.__pr_loc_target = el;
      return {{ status: 'ready', x: readyPt.x, y: readyPt.y }};
    }}
    const r = __prTopViewportRect(el);
    window.__pr_loc_target = el;
    return {{ status: 'ready', x: r.left + r.width * 0.5, y: r.top + r.height * 0.5 }};
  }}

  const first = await probeOnce();
  if (first.status === 'ready' || TIMEOUT_MS === 0) {{
    return first;
  }}

  return await new Promise((resolve) => {{
    let done = false;
    let checking = false;
    let lastRes = first;
    const finish = (res) => {{
      if (done) return;
      done = true;
      obs.disconnect();
      clearInterval(iv);
      clearTimeout(tm);
      resolve(res);
    }};
    const check = async () => {{
      if (done || checking) return;
      checking = true;
      try {{
        const res = await probeOnce();
        lastRes = res;
        if (res.status === 'ready') {{
          finish(res);
        }}
      }} catch (_) {{}}
      checking = false;
    }};
    const obs = new MutationObserver(() => {{ void check(); }});
    if (document.documentElement) {{
      obs.observe(document.documentElement, {{ childList: true, subtree: true, attributes: true, characterData: true }});
    }}
    const iv = setInterval(() => {{ void check(); }}, 60);
    const tm = setTimeout(() => finish(lastRes), TIMEOUT_MS);
  }});
}})()"#
    )
}

pub fn build_query_locator_js(
    chain: Option<&LocatorChain>,
    query: &LocatorQueryKind,
    timeout_ms: u64,
) -> String {
    let chain_json = json!(chain);
    // The user function is spliced in as source (not `eval`-ed in the page) so pages with a
    // strict Content-Security-Policy can still be queried.
    let (query_json, user_fn, user_arg) = match query {
        LocatorQueryKind::Evaluate { expression, arg } => (
            json!({ "query": "evaluate" }),
            format!("({expression})"),
            json!(arg),
        ),
        LocatorQueryKind::EvaluateAll { expression, arg } => (
            json!({ "query": "evaluate_all" }),
            format!("({expression})"),
            json!(arg),
        ),
        other => (json!(other), "null".to_string(), json!(null)),
    };
    format!(
        r#"(async () => {{
  {LOCATOR_RUNTIME_CORE}
  const CHAIN = {chain_json};
  const QUERY = {query_json};
  const TIMEOUT_MS = {timeout_ms};
  const USER_ARG = {user_arg};
  // Resolves a user-function result (possibly a promise) into the reply envelope.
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
  if (QUERY.query === 'evaluate_all') {{
    return await __prSettle(__prCallUser(__prEvalChain([document.documentElement], CHAIN)));
  }}

  if (QUERY.query === 'page_url') return window.location.href;
  if (QUERY.query === 'page_title') return document.title;
  if (QUERY.query === 'page_content') return document.documentElement ? document.documentElement.outerHTML : '';
  if (QUERY.query === 'count') {{
    return __prEvalChain([document.documentElement], CHAIN).length;
  }}

  const evalImmediate = () => {{
    const matched = __prEvalChain([document.documentElement], CHAIN);
    if (QUERY.query === 'is_visible') {{
      if (matched.length === 0) return {{ ok: true, value: false }};
      if (matched.length > 1) return {{ strict_violation: true, count: matched.length, previews: matched.slice(0, 3).map(__prDescribeEl) }};
      return {{ ok: true, value: __prIsVisible(matched[0]) }};
    }}
    if (matched.length === 0) return {{ not_found: true }};
    if (matched.length > 1) return {{ strict_violation: true, count: matched.length, previews: matched.slice(0, 3).map(__prDescribeEl) }};
    const el = matched[0];
    switch (QUERY.query) {{
      case 'text_content': return {{ ok: true, value: el.textContent }};
      case 'inner_text': return {{ ok: true, value: el.innerText }};
      case 'input_value': return {{ ok: true, value: el.value ?? '' }};
      case 'get_attribute': return {{ ok: true, value: el.getAttribute(QUERY.name) }};
      case 'is_enabled': return {{ ok: true, value: __prIsEnabled(el) }};
      case 'is_checked': return {{ ok: true, value: __prIsChecked(el) }};
      case 'evaluate': return __prCallUser(el);
      case 'bounding_box': {{
        if (!__prIsVisible(el)) return {{ ok: true, value: null }};
        const r = __prTopViewportRect(el);
        return {{ ok: true, value: {{ x: r.left, y: r.top, width: r.width, height: r.height }} }};
      }}
      default: return {{ ok: true, value: null }};
    }}
  }};

  const immediate = evalImmediate();
  if (immediate.ok || TIMEOUT_MS <= 0) return await __prSettle(immediate);

  return await __prSettle(await new Promise((resolve) => {{
    let done = false;
    let last = immediate;
    const finish = (v) => {{
      if (done) return;
      done = true;
      obs.disconnect();
      clearInterval(iv);
      clearTimeout(tm);
      resolve(v);
    }};
    const check = () => {{
      try {{
        const res = evalImmediate();
        last = res;
        if (res.ok) finish(res);
      }} catch (_) {{}}
    }};
    const obs = new MutationObserver(check);
    if (document.documentElement) {{
      obs.observe(document.documentElement, {{ childList: true, subtree: true, attributes: true, characterData: true }});
    }}
    const iv = setInterval(check, 60);
    const tm = setTimeout(() => finish(last.strict_violation ? last : {{ not_found: true }}), TIMEOUT_MS);
  }}));
}})()"#
    )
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
        r#"(async () => {{
  {LOCATOR_RUNTIME_CORE}
  const CHAIN = {chain_json};
  const ASSERT = {assert_json};
  const NEGATE = {negate};
  const TIMEOUT_MS = {timeout_ms};

  function evaluateOnce() {{
    const matched = __prEvalChain([document.documentElement], CHAIN);

    if (ASSERT.assert === 'to_have_count') {{
      const rawOk = matched.length === ASSERT.count;
      const passed = NEGATE ? !rawOk : rawOk;
      return {{
        passed,
        strict_violation: false,
        expected: String(ASSERT.count),
        actual: String(matched.length),
        message: passed ? '' : `expected count ${{NEGATE ? 'not ' : ''}}${{ASSERT.count}}, received ${{matched.length}}`,
      }};
    }}

    const isMultiText = ASSERT.match_all || (Array.isArray(ASSERT.expected) && ASSERT.expected.length > 1);
    if ((ASSERT.assert === 'to_have_text' || ASSERT.assert === 'to_contain_text' || ASSERT.assert === 'to_have_class') && isMultiText) {{
      const expList = ASSERT.expected || [];
      const actualList = matched.map(node => {{
        if (ASSERT.assert === 'to_have_class') return node.getAttribute('class') || '';
        return ASSERT.assert === 'to_have_text' && ASSERT.use_inner_text ? (node.innerText || '') : (node.textContent || node.innerText || '');
      }});
      const exactMode = ASSERT.assert !== 'to_contain_text';
      const ignoreCase = !!ASSERT.ignore_case;
      const rawOk = actualList.length === expList.length
        && expList.every((m, idx) => __prMatches(actualList[idx], m, exactMode, ignoreCase));
      const passed = NEGATE ? !rawOk : rawOk;
      const expectedStr = JSON.stringify(expList.map(m => m?.value ?? `/${{m?.source}}/`));
      const actualStr = JSON.stringify(actualList.map(__prNormWs));
      return {{
        passed,
        strict_violation: false,
        expected: NEGATE ? `not ${{expectedStr}}` : expectedStr,
        actual: actualStr,
        message: passed ? '' : `expect(locator).${{NEGATE ? 'not.' : ''}}${{ASSERT.assert}}(${{expectedStr}}) failed`,
      }};
    }}

    if (matched.length > 1) {{
      return {{
        passed: false,
        strict_violation: true,
        expected: '1 element',
        actual: `${{matched.length}} elements: ${{matched.slice(0, 3).map(__prDescribeEl).join(', ')}}`,
        message: `strict mode violation: locator resolved to ${{matched.length}} elements`,
      }};
    }}

    if (ASSERT.assert === 'to_be_visible') {{
      const rawOk = matched.length === 1 && __prIsVisible(matched[0]);
      const passed = NEGATE ? !rawOk : rawOk;
      return {{
        passed,
        strict_violation: false,
        expected: NEGATE ? 'hidden' : 'visible',
        actual: rawOk ? 'visible' : (matched.length === 0 ? 'not found' : 'hidden'),
        message: passed ? '' : `expected element to be ${{NEGATE ? 'hidden' : 'visible'}}`,
      }};
    }}

    if (ASSERT.assert === 'to_be_hidden') {{
      const rawOk = matched.length === 0 || !__prIsVisible(matched[0]);
      const passed = NEGATE ? !rawOk : rawOk;
      return {{
        passed,
        strict_violation: false,
        expected: NEGATE ? 'visible' : 'hidden',
        actual: rawOk ? 'hidden' : 'visible',
        message: passed ? '' : `expected element to be ${{NEGATE ? 'visible' : 'hidden'}}`,
      }};
    }}

    if (matched.length === 0) {{
      return {{
        passed: false,
        strict_violation: false,
        expected: ASSERT.assert,
        actual: 'not found',
        message: `locator matched 0 elements`,
      }};
    }}

    const el = matched[0];
    let rawOk = false;
    let expectedStr = '';
    let actualStr = '';

    switch (ASSERT.assert) {{
      case 'to_be_enabled':
        rawOk = __prIsEnabled(el);
        expectedStr = 'enabled';
        actualStr = rawOk ? 'enabled' : 'disabled';
        break;
      case 'to_be_disabled':
        rawOk = !__prIsEnabled(el);
        expectedStr = 'disabled';
        actualStr = rawOk ? 'disabled' : 'enabled';
        break;
      case 'to_be_checked':
        rawOk = __prIsChecked(el) === ASSERT.checked;
        expectedStr = String(ASSERT.checked);
        actualStr = String(__prIsChecked(el));
        break;
      case 'to_be_focused':
        rawOk = __prDeepActiveElement() === el;
        expectedStr = 'focused';
        actualStr = rawOk ? 'focused' : __prDescribeEl(__prDeepActiveElement() || document.body);
        break;
      case 'to_have_text': {{
        const actual = ASSERT.use_inner_text ? (el.innerText || '') : (el.textContent || '');
        const m = ASSERT.expected[0];
        rawOk = __prMatches(actual, m, true, !!ASSERT.ignore_case);
        expectedStr = m?.value ?? `/${{m?.source}}/`;
        actualStr = __prNormWs(actual);
        break;
      }}
      case 'to_contain_text': {{
        const actual = el.innerText || el.textContent || '';
        const m = ASSERT.expected[0];
        rawOk = __prMatches(actual, m, false, !!ASSERT.ignore_case);
        expectedStr = m?.value ?? `/${{m?.source}}/`;
        actualStr = __prNormWs(actual);
        break;
      }}
      case 'to_have_value': {{
        const actual = el.value ?? '';
        rawOk = __prMatches(actual, ASSERT.expected, true);
        expectedStr = ASSERT.expected?.value ?? `/${{ASSERT.expected?.source}}/`;
        actualStr = actual;
        break;
      }}
      case 'to_have_attribute': {{
        const actual = el.getAttribute(ASSERT.name);
        if (ASSERT.expected) {{
          rawOk = actual !== null && __prMatches(actual, ASSERT.expected, true);
          expectedStr = `${{ASSERT.name}}=${{ASSERT.expected.value ?? ASSERT.expected.source}}`;
        }} else {{
          rawOk = actual !== null;
          expectedStr = `has attribute ${{ASSERT.name}}`;
        }}
        actualStr = actual === null ? '<missing>' : `${{ASSERT.name}}=${{actual}}`;
        break;
      }}
      case 'to_have_class': {{
        const actual = el.getAttribute('class') || '';
        const m = ASSERT.expected[0];
        rawOk = __prMatches(actual, m, true);
        expectedStr = m?.value ?? `/${{m?.source}}/`;
        actualStr = actual;
        break;
      }}
    }}

    const passed = NEGATE ? !rawOk : rawOk;
    return {{
      passed,
      strict_violation: false,
      expected: NEGATE ? `not ${{expectedStr}}` : expectedStr,
      actual: actualStr,
      message: passed ? '' : `expect(locator).${{NEGATE ? 'not.' : ''}}${{ASSERT.assert}}(${{JSON.stringify(expectedStr)}}) failed`,
    }};
  }}

  const immediate = evaluateOnce();
  if (immediate.passed || TIMEOUT_MS <= 0) return immediate;

  return await new Promise((resolve) => {{
    let done = false;
    let last = immediate;
    const finish = (r) => {{
      if (done) return;
      done = true;
      obs.disconnect();
      window.removeEventListener('input', check, true);
      window.removeEventListener('change', check, true);
      window.removeEventListener('focusin', check, true);
      clearInterval(iv);
      clearTimeout(tm);
      resolve(r);
    }};
    const check = () => {{
      try {{
        const r = evaluateOnce();
        last = r;
        if (r.passed) finish(r);
      }} catch (_) {{}}
    }};
    const obs = new MutationObserver(check);
    if (document.documentElement) {{
      obs.observe(document.documentElement, {{ childList: true, subtree: true, attributes: true, characterData: true }});
    }}
    window.addEventListener('input', check, true);
    window.addEventListener('change', check, true);
    window.addEventListener('focusin', check, true);
    const iv = setInterval(check, 80);
    const tm = setTimeout(() => finish(last), TIMEOUT_MS);
  }});
}})()"#
    )
}

fn build_assert_page_preamble_js(assertion: &PageAssertionKind, negate: bool) -> String {
    let assert_json = json!(assertion);
    format!(
        r#"  {LOCATOR_RUNTIME_CORE}
  const ASSERT = {assert_json};
  const NEGATE = {negate};

  function evaluateOnce() {{
    const actual = ASSERT.assert === 'to_have_url' ? window.location.href : document.title;
    const rawOk = __prMatches(actual, ASSERT.expected, true);
    const passed = NEGATE ? !rawOk : rawOk;
    const expectedStr = ASSERT.expected?.value ?? `/${{ASSERT.expected?.source}}/`;
    return {{
      passed,
      strict_violation: false,
      expected: NEGATE ? `not ${{expectedStr}}` : expectedStr,
      actual,
      url: window.location.href,
      title: document.title,
      rs: document.readyState || 'complete',
      hasBody: !!document.body,
      hasTitleEl: !!document.querySelector('title'),
      message: passed ? '' : `expect(page).${{NEGATE ? 'not.' : ''}}${{ASSERT.assert}}(${{JSON.stringify(expectedStr)}}) failed`,
    }};
  }}"#
    )
}

pub fn build_assert_page_once_js(assertion: &PageAssertionKind, negate: bool) -> String {
    let preamble = build_assert_page_preamble_js(assertion, negate);
    format!(
        r#"(() => {{
{preamble}
  return evaluateOnce();
}})()"#
    )
}

pub fn build_assert_page_js(
    assertion: &PageAssertionKind,
    negate: bool,
    timeout_ms: u64,
) -> String {
    let preamble = build_assert_page_preamble_js(assertion, negate);
    format!(
        r#"(async () => {{
{preamble}
  const TIMEOUT_MS = {timeout_ms};

  const immediate = evaluateOnce();
  if (immediate.passed) return immediate;

  return await new Promise((resolve) => {{
    let done = false;
    let last = immediate;
    const finish = (r) => {{
      if (done) return;
      done = true;
      obs.disconnect();
      window.removeEventListener('popstate', check);
      window.removeEventListener('hashchange', check);
      clearInterval(iv);
      clearTimeout(tm);
      resolve(r);
    }};
    const check = () => {{
      try {{
        const r = evaluateOnce();
        last = r;
        if (r.passed) finish(r);
      }} catch (_) {{}}
    }};
    const obs = new MutationObserver(check);
    if (document.documentElement) {{
      obs.observe(document.documentElement, {{ childList: true, subtree: true, characterData: true }});
    }}
    window.addEventListener('popstate', check);
    window.addEventListener('hashchange', check);
    const iv = setInterval(check, 60);
    const tm = setTimeout(() => finish(last), TIMEOUT_MS);
  }});
}})()"#
    )
}

pub fn build_bounding_boxes_js(chains: &[LocatorChain]) -> String {
    let chains_json = json!(chains);
    format!(
        r#"(() => {{
  {LOCATOR_RUNTIME_CORE}
  const CHAINS = {chains_json};
  return CHAINS.map(c => {{
    const matched = __prEvalChain([document.documentElement], c);
    if (!matched.length || !__prIsVisible(matched[0])) return null;
    const r = __prTopViewportRect(matched[0]);
    return {{ x: r.left, y: r.top, width: r.width, height: r.height }};
  }});
}})()"#
    )
}

/// Computes a resilient Playwright TypeScript locator expression for `this` DOM element.
pub const EXTRACT_RESILIENT_SELECTOR_FN_JS: &str = r#"function(fallbackCss) {
  const el = this;
  if (!el || !el.isConnected) return null;

  const esc = (s) => JSON.stringify(String(s));
  const norm = (s) => String(s ?? '').replace(/\s+/g, ' ').trim();

  const ownerDoc = el.ownerDocument || document;
  const allDeep = (root = ownerDoc.documentElement) => {
    const out = [];
    const walk = (node) => {
      if (!node || node.nodeType !== 1) return;
      out.push(node);
      if (node.shadowRoot) {
        for (const c of node.shadowRoot.children) walk(c);
      }
      for (const c of node.children) walk(c);
    };
    walk(root);
    return out;
  };
  const allNodes = allDeep();

  const testId = el.getAttribute('data-testid');
  if (testId && allNodes.filter(n => n.getAttribute('data-testid') === testId).length === 1) {
    return `page.getByTestId(${esc(testId)})`;
  }

  const inferRole = (n) => {
    const exp = (n.getAttribute('role') || '').trim().toLowerCase();
    if (exp) return exp;
    if (n.tagName === 'A' && n.hasAttribute('href')) return 'link';
    if (n.tagName === 'BUTTON' || n.tagName === 'SUMMARY') return 'button';
    if (/^H[1-6]$/.test(n.tagName)) return 'heading';
    if (n.tagName === 'SELECT') return 'combobox';
    if (n.tagName === 'TEXTAREA') return 'textbox';
    if (n.tagName === 'INPUT') {
      const t = (n.type || 'text').toLowerCase();
      if (t === 'checkbox') return 'checkbox';
      if (t === 'radio') return 'radio';
      if (t === 'submit' || t === 'button') return 'button';
      if (t === 'search') return 'searchbox';
      return 'textbox';
    }
    return '';
  };

  const getLabel = (n) => {
    const al = n.getAttribute('aria-label');
    if (al && al.trim()) return norm(al);
    if (n.id) {
      const rootNode = n.getRootNode();
      const escId = CSS.escape(n.id);
      const lbl = (rootNode?.querySelector ? rootNode.querySelector(`label[for="${escId}"]`) : null)
        || ownerDoc.querySelector(`label[for="${escId}"]`);
      if (lbl && lbl.innerText.trim()) return norm(lbl.innerText);
    }
    const cl = n.closest('label');
    if (cl) {
      const clone = cl.cloneNode(true);
      clone.querySelectorAll('input,select,textarea').forEach(x => x.remove());
      const t = norm(clone.innerText);
      if (t) return t;
    }
    return '';
  };

  const accName = (n) => {
    const lbl = getLabel(n);
    if (lbl) return lbl;
    for (const a of ['placeholder', 'title', 'alt']) {
      const v = n.getAttribute(a);
      if (v && v.trim()) return norm(v);
    }
    if (n.tagName === 'INPUT' && ['submit', 'button', 'reset'].includes((n.type || '').toLowerCase()) && n.value) {
      return norm(n.value);
    }
    return norm(n.innerText || n.textContent || '').slice(0, 80);
  };

  const role = inferRole(el);
  const name = accName(el);
  if (role && name) {
    const same = allNodes.filter(n => inferRole(n) === role && accName(n) === name);
    if (same.length === 1) {
      return `page.getByRole(${esc(role)}, { name: ${esc(name)} })`;
    }
  }

  const label = getLabel(el);
  if (label) {
    const same = allNodes.filter(n => ['INPUT', 'SELECT', 'TEXTAREA'].includes(n.tagName) && getLabel(n) === label);
    if (same.length === 1) {
      return `page.getByLabel(${esc(label)})`;
    }
  }

  const ph = el.getAttribute('placeholder');
  if (ph && allNodes.filter(n => n.getAttribute('placeholder') === ph).length === 1) {
    return `page.getByPlaceholder(${esc(ph)})`;
  }

  const txt = norm(el.innerText || '');
  if (txt && txt.length <= 60) {
    return `page.getByText(${esc(txt)}, { exact: true })`;
  }

  if (fallbackCss) {
    return `page.locator(${esc(fallbackCss)})`;
  }
  return null;
}"#;
