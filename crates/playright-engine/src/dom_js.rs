use crate::{FormFieldDraft, OriginStorageSnapshot};
use serde_json::json;

/// Injected via `Page.addScriptToEvaluateOnNewDocument` on every context/page.
pub const INIT_BOOTSTRAP_JS: &str = r#"(() => {
  if (window.__pr_bootstrapped) return;
  window.__pr_bootstrapped = true;
  window.__pr_last_mutation = performance.now();

  const touch = () => { window.__pr_last_mutation = performance.now(); };
  const startObserver = () => {
    const target = document.documentElement || document;
    if (!target || window.__pr_observer) return;
    const obs = new MutationObserver(touch);
    obs.observe(target, { childList: true, subtree: true, attributes: true, characterData: true });
    window.__pr_observer = obs;
  };
  if (document.documentElement) {
    startObserver();
  } else {
    document.addEventListener('DOMContentLoaded', startObserver, { once: true });
  }
})();"#;

/// Single-pass interactive DOM/ShadowDOM/iframe extractor storing `window.__pr_last_nodes` for backendNodeId binding.
pub fn build_extract_interactive_js(full_page: bool, max_badges: usize) -> String {
    format!(
        r#"(() => {{
  const FULL_PAGE = {full_page};
  const MAX_BADGES = {max_badges};
  const VW = window.innerWidth || 1280;
  const VH = window.innerHeight || 800;

  const INTERACTIVE_TAGS = new Set(['BUTTON', 'INPUT', 'SELECT', 'TEXTAREA', 'SUMMARY']);
  const INTERACTIVE_ROLES = new Set([
    'button', 'link', 'textbox', 'searchbox', 'spinbutton', 'checkbox',
    'radio', 'combobox', 'menuitem', 'tab', 'switch', 'option'
  ]);

  function isVisible(el, rect, viewWin) {{
    if (!rect || rect.width < 2 || rect.height < 2) return false;
    const style = (viewWin || window).getComputedStyle(el);
    if (style.display === 'none' || style.visibility === 'hidden' || parseFloat(style.opacity) === 0) {{
      return false;
    }}
    if (!FULL_PAGE) {{
      if (rect.bottom <= 0 || rect.top >= VH || rect.right <= 0 || rect.left >= VW) {{
        return false;
      }}
    }}
    return true;
  }}

  function inferRole(el) {{
    const explicit = (el.getAttribute('role') || '').trim().toLowerCase();
    if (explicit) return explicit;
    const tag = el.tagName;
    if (tag === 'A' && el.hasAttribute('href')) return 'link';
    if (tag === 'BUTTON' || tag === 'SUMMARY') return 'button';
    if (tag === 'SELECT') return 'combobox';
    if (tag === 'TEXTAREA') return 'textbox';
    if (tag === 'INPUT') {{
      const t = (el.getAttribute('type') || 'text').toLowerCase();
      if (t === 'checkbox') return 'checkbox';
      if (t === 'radio') return 'radio';
      if (t === 'submit' || t === 'button' || t === 'reset') return 'button';
      if (t === 'search') return 'searchbox';
      return 'textbox';
    }}
    return 'button';
  }}

  function accessibleName(el, doc) {{
    const labelledBy = el.getAttribute('aria-labelledby');
    if (labelledBy) {{
      const parts = labelledBy.split(/\s+/).map(id => doc.getElementById(id)?.innerText?.trim()).filter(Boolean);
      if (parts.length) return parts.join(' ').slice(0, 80);
    }}
    const ariaLabel = el.getAttribute('aria-label');
    if (ariaLabel && ariaLabel.trim()) return ariaLabel.trim().slice(0, 80);
    if (el.id) {{
      const lbl = doc.querySelector(`label[for="${{CSS.escape(el.id)}}"]`);
      if (lbl && lbl.innerText.trim()) return lbl.innerText.trim().slice(0, 80);
    }}
    const closestLbl = el.closest('label');
    if (closestLbl) {{
      const clone = closestLbl.cloneNode(true);
      clone.querySelectorAll('input,select,textarea').forEach(n => n.remove());
      const txt = clone.innerText?.trim();
      if (txt) return txt.slice(0, 80);
    }}
    for (const attr of ['placeholder', 'title', 'alt']) {{
      const v = el.getAttribute(attr);
      if (v && v.trim()) return v.trim().slice(0, 80);
    }}
    if (el.tagName === 'INPUT' && ['submit', 'button', 'reset'].includes((el.type || '').toLowerCase()) && el.value) {{
      return el.value.trim().slice(0, 80);
    }}
    const txt = (el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim();
    return txt.slice(0, 80);
  }}

  function buildUniqueCss(el, doc) {{
    const testId = el.getAttribute('data-testid');
    if (testId) {{
      const sel = `[data-testid="${{CSS.escape(testId)}}"]`;
      if (doc.querySelectorAll(sel).length === 1) return sel;
    }}
    if (el.id) {{
      const sel = `#${{CSS.escape(el.id)}}`;
      if (doc.querySelectorAll(sel).length === 1) return sel;
    }}
    const parts = [];
    let cur = el;
    while (cur && cur.nodeType === 1 && cur !== doc.documentElement && parts.length < 5) {{
      let part = cur.tagName.toLowerCase();
      if (cur.id) {{
        part = `#${{CSS.escape(cur.id)}}`;
        parts.unshift(part);
        break;
      }}
      const parent = cur.parentElement;
      if (parent) {{
        const sameTag = Array.from(parent.children).filter(c => c.tagName === cur.tagName);
        if (sameTag.length > 1) {{
          const idx = sameTag.indexOf(cur) + 1;
          part += `:nth-of-type(${{idx}})`;
        }}
      }}
      parts.unshift(part);
      cur = parent;
    }}
    return parts.join(' > ');
  }}

  function isCandidate(el) {{
    if (el.nodeType !== 1) return false;
    const tag = el.tagName;
    if (tag === 'A' && el.hasAttribute('href')) return true;
    if (INTERACTIVE_TAGS.has(tag)) {{
      if (tag === 'INPUT' && (el.type || '').toLowerCase() === 'hidden') return false;
      return true;
    }}
    const role = (el.getAttribute('role') || '').trim().toLowerCase();
    if (INTERACTIVE_ROLES.has(role)) return true;
    if (el.isContentEditable) return true;
    const tabIdx = el.getAttribute('tabindex');
    if (tabIdx !== null && tabIdx !== '-1') return true;
    if (getComputedStyle(el).cursor === 'pointer') {{
      const hasInteractiveChild = el.querySelector('a,button,input,select,textarea,[role="button"]');
      if (!hasInteractiveChild && (el.innerText || el.getAttribute('aria-label') || '').trim().length > 0) {{
        return true;
      }}
    }}
    return false;
  }}

  const items = [];
  function walkRoot(root, doc, offsetX, offsetY, clipRect) {{
    const viewWin = doc.defaultView || window;
    const walker = doc.createTreeWalker(root, NodeFilter.SHOW_ELEMENT);
    let node = walker.currentNode;
    while (node) {{
      if (isCandidate(node)) {{
        const rect = node.getBoundingClientRect();
        const absRect = {{
          x: rect.left + offsetX,
          y: rect.top + offsetY,
          width: rect.width,
          height: rect.height,
          left: rect.left + offsetX,
          top: rect.top + offsetY,
          right: rect.right + offsetX,
          bottom: rect.bottom + offsetY,
        }};
        const inClip = !clipRect || (
          absRect.right > clipRect.left &&
          absRect.left < clipRect.right &&
          absRect.bottom > clipRect.top &&
          absRect.top < clipRect.bottom
        );
        if (inClip && isVisible(node, absRect, viewWin)) {{
          const role = inferRole(node);
          let value = null;
          if (node.tagName === 'INPUT') {{
            const t = (node.type || 'text').toLowerCase();
            if (t === 'password') {{
              value = node.value ? '••••' : '';
            }} else if (t !== 'checkbox' && t !== 'radio' && t !== 'submit' && t !== 'button') {{
              value = node.value ?? '';
            }}
          }} else if (node.tagName === 'TEXTAREA' || node.tagName === 'SELECT') {{
            value = node.value ?? '';
          }}
          let checked = null;
          if (role === 'checkbox' || role === 'radio' || role === 'switch') {{
            checked = typeof node.checked === 'boolean'
              ? node.checked
              : node.getAttribute('aria-checked') === 'true';
          }}
          items.push({{
            el: node,
            meta: {{
              role,
              name: accessibleName(node, doc),
              value: value === '' ? null : value,
              placeholder: node.getAttribute('placeholder') || null,
              disabled: !!(node.disabled || node.getAttribute('aria-disabled') === 'true'),
              checked,
              x: Math.max(0, absRect.x),
              y: Math.max(0, absRect.y),
              width: absRect.width,
              height: absRect.height,
              fallback_css: buildUniqueCss(node, doc),
              backend_node_id: null
            }}
          }});
        }}
      }}
      if (node.shadowRoot) {{
        walkRoot(node.shadowRoot, doc, offsetX, offsetY, clipRect);
      }}
      if (node.tagName === 'IFRAME' || node.tagName === 'FRAME') {{
        try {{
          if (node.contentDocument && node.contentDocument.body) {{
            const ir = node.getBoundingClientRect();
            const cs = viewWin.getComputedStyle(node);
            const bl = parseFloat(cs.borderLeftWidth) || 0;
            const bt = parseFloat(cs.borderTopWidth) || 0;
            const pl = parseFloat(cs.paddingLeft) || 0;
            const pt = parseFloat(cs.paddingTop) || 0;
            const childOffX = offsetX + ir.left + bl + pl;
            const childOffY = offsetY + ir.top + bt + pt;
            const frameClip = {{
              left: childOffX,
              top: childOffY,
              right: childOffX + node.clientWidth,
              bottom: childOffY + node.clientHeight,
            }};
            const nextClip = clipRect ? {{
              left: Math.max(clipRect.left, frameClip.left),
              top: Math.max(clipRect.top, frameClip.top),
              right: Math.min(clipRect.right, frameClip.right),
              bottom: Math.min(clipRect.bottom, frameClip.bottom),
            }} : frameClip;
            walkRoot(node.contentDocument.body, node.contentDocument, childOffX, childOffY, nextClip);
          }}
        }} catch (_) {{}}
      }}
      node = walker.nextNode();
    }}
  }}

  if (document.body) {{
    const initOffsetX = FULL_PAGE ? (window.scrollX || 0) : 0;
    const initOffsetY = FULL_PAGE ? (window.scrollY || 0) : 0;
    walkRoot(document.body, document, initOffsetX, initOffsetY, null);
  }}

  items.sort((a, b) => {{
    const rowA = Math.floor(a.meta.y / 12);
    const rowB = Math.floor(b.meta.y / 12);
    if (rowA !== rowB) return rowA - rowB;
    return a.meta.x - b.meta.x;
  }});

  const capped = items.slice(0, MAX_BADGES);
  window.__pr_last_nodes = capped.map(x => x.el);
  return capped.map(x => x.meta);
}})()"#
    )
}

pub fn build_resolve_selector_js(
    fallback_css: Option<&str>,
    role_name: Option<(&str, &str)>,
    text_query: Option<&str>,
) -> String {
    let css_json = serde_json::to_string(&fallback_css).unwrap_or("null".into());
    let role_json = serde_json::to_string(&role_name.map(|(r, _)| r)).unwrap_or("null".into());
    let name_json = serde_json::to_string(&role_name.map(|(_, n)| n)).unwrap_or("null".into());
    let text_json = serde_json::to_string(&text_query).unwrap_or("null".into());

    format!(
        r#"(() => {{
  const css = {css_json};
  const role = {role_json};
  const accName = {name_json};
  const textQuery = {text_json};

  function allElements(root = document.body) {{
    const out = [];
    if (!root) return out;
    const doc = root.ownerDocument || document;
    const w = doc.createTreeWalker(root, NodeFilter.SHOW_ELEMENT);
    let n = w.currentNode;
    while (n) {{
      out.push(n);
      if (n.shadowRoot) out.push(...allElements(n.shadowRoot));
      if (n.tagName === 'IFRAME') {{
        try {{
          if (n.contentDocument && n.contentDocument.body) {{
            out.push(...allElements(n.contentDocument.body));
          }}
        }} catch (_) {{}}
      }}
      n = w.nextNode();
    }}
    return out;
  }}

  function deepQuerySelector(selector, root = document) {{
    try {{
      const direct = root.querySelector(selector);
      if (direct) return direct;
    }} catch (_) {{
      return null;
    }}
    const base = root === document ? document.documentElement : root;
    if (!base) return null;
    for (const el of allElements(base)) {{
      if (el.shadowRoot) {{
        const found = deepQuerySelector(selector, el.shadowRoot);
        if (found) return found;
      }}
      if (el.tagName === 'IFRAME') {{
        try {{
          if (el.contentDocument) {{
            const found = deepQuerySelector(selector, el.contentDocument);
            if (found) return found;
          }}
        }} catch (_) {{}}
      }}
    }}
    return null;
  }}

  function getAccName(el) {{
    const doc = el.ownerDocument || document;
    const al = el.getAttribute('aria-label');
    if (al) return al.trim();
    if (el.id) {{
      const rootNode = el.getRootNode();
      const esc = CSS.escape(el.id);
      const localLbl = rootNode?.querySelector ? rootNode.querySelector(`label[for="${{esc}}"]`) : null;
      const lbl = localLbl || doc.querySelector(`label[for="${{esc}}"]`);
      if (lbl) return lbl.innerText.trim();
    }}
    for (const a of ['placeholder', 'title', 'alt']) {{
      const v = el.getAttribute(a);
      if (v) return v.trim();
    }}
    return (el.innerText || el.textContent || el.value || '').replace(/\s+/g, ' ').trim();
  }}

  function inferRole(el) {{
    const r = (el.getAttribute('role') || '').trim().toLowerCase();
    if (r) return r;
    if (el.tagName === 'A' && el.hasAttribute('href')) return 'link';
    if (el.tagName === 'BUTTON' || el.tagName === 'SUMMARY') return 'button';
    if (el.tagName === 'SELECT') return 'combobox';
    if (el.tagName === 'TEXTAREA') return 'textbox';
    if (el.tagName === 'INPUT') {{
      const t = (el.type || 'text').toLowerCase();
      if (t === 'checkbox') return 'checkbox';
      if (t === 'radio') return 'radio';
      if (t === 'submit' || t === 'button') return 'button';
      return 'textbox';
    }}
    return '';
  }}

  if (role && accName !== null) {{
    const all = allElements();
    const matches = all.filter(el => inferRole(el) === role && getAccName(el) === accName);
    if (matches.length === 1) return matches[0];
    if (matches.length > 0 && !css) return matches[0];
  }}

  if (css) {{
    const el = deepQuerySelector(css);
    if (el) return el;
  }}

  if (textQuery) {{
    const needle = textQuery.toLowerCase();
    const all = allElements();
    const exact = all.find(el => getAccName(el).toLowerCase() === needle);
    if (exact) return exact;
    const partial = all.find(el => getAccName(el).toLowerCase().includes(needle));
    if (partial) return partial;
  }}

  return null;
}})()"#
    )
}

/// Evaluates actionability (connected, scrolled into view, 2-rAF stable, enabled, hit-test verified) on `this` element.
pub const CHECK_ACTIONABILITY_FN_JS: &str = r#"async function(force) {
  const el = this;
  if (!el || !el.isConnected) return { status: 'not_found' };

  const chain = [];
  let curNode = el;
  while (curNode) {
    chain.push(curNode);
    curNode = curNode.ownerDocument?.defaultView?.frameElement || null;
  }
  chain.reverse();
  for (const node of chain) {
    try { node.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' }); } catch (_) {}
  }

  const nextFrame = () => new Promise(r => requestAnimationFrame(() => r()));
  const topRectOf = (target) => {
    const r = target.getBoundingClientRect();
    let left = r.left;
    let top = r.top;
    let width = r.width;
    let height = r.height;
    let visL = left;
    let visT = top;
    let visR = left + width;
    let visB = top + height;
    let doc = target.ownerDocument;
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
  };

  await nextFrame();
  const r1 = topRectOf(el);
  if (r1.width <= 0 || r1.height <= 0) return { status: 'not_visible' };
  const elWin = el.ownerDocument?.defaultView || window;
  const style = elWin.getComputedStyle(el);
  if (style.display === 'none' || style.visibility === 'hidden' || (!force && parseFloat(style.opacity) === 0)) {
    return { status: 'not_visible' };
  }

  await nextFrame();
  const r2 = topRectOf(el);
  if (
    Math.abs(r1.left - r2.left) > 0.5 ||
    Math.abs(r1.top - r2.top) > 0.5 ||
    Math.abs(r1.width - r2.width) > 0.5 ||
    Math.abs(r1.height - r2.height) > 0.5
  ) {
    return { status: 'not_stable' };
  }

  if (!force && (el.disabled || el.getAttribute('aria-disabled') === 'true')) {
    return { status: 'disabled' };
  }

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

  const deepElementFromPoint = (x, y) => {
    let root = document;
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
  };
  const composedContains = (ancestor, desc) => {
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
  };

  let lastBlocker = 'unknown overlay';
  for (const [px, py] of points) {
    if (px < 0 || py < 0 || px > window.innerWidth || py > window.innerHeight) continue;
    const hit = deepElementFromPoint(px, py);
    if (force || (hit && (hit === el || composedContains(el, hit) || composedContains(hit, el)))) {
      return { status: 'ready', x: px, y: py, backend_node_id: null };
    }
    if (hit) {
      const role = hit.getAttribute('role') ? `[role=${hit.getAttribute('role')}]` : '';
      const txt = (hit.innerText || '').trim().slice(0, 40);
      lastBlocker = `${hit.tagName.toLowerCase()}${role}${txt ? ` '${txt}'` : ''}`;
    }
  }
  return { status: 'obscured', blocker: lastBlocker };
}"#;

/// Shared `<select>` helper supporting structured `SelectOptionSpec` (`value`, `label`, `index`)
/// as well as untyped CLI fallback strings.
pub const SELECT_OPTIONS_FN_JS: &str = r#"function(specs, fallbackValues) {
  const el = this;
  if (!el || el.tagName !== 'SELECT') {
    throw new Error('target element is not a <select>');
  }
  const opts = Array.from(el.options || []);
  const matched = [];
  const wantSpecs = Array.isArray(specs) && specs.length > 0;
  const wantFallback = !wantSpecs && Array.isArray(fallbackValues) ? fallbackValues : [];

  for (const opt of opts) {
    let hit = false;
    if (wantSpecs) {
      hit = specs.some(s => {
        if (s.index !== undefined && s.index !== null) {
          return opt.index === s.index;
        }
        if (s.value !== undefined && s.value !== null && s.label !== undefined && s.label !== null) {
          return opt.value === s.value && opt.text.trim() === s.label;
        }
        if (s.value !== undefined && s.value !== null) {
          return opt.value === s.value;
        }
        if (s.label !== undefined && s.label !== null) {
          return opt.text.trim() === s.label || opt.label === s.label;
        }
        return false;
      });
    } else {
      hit = wantFallback.some(v => opt.value === v || opt.text.trim() === v || opt.label === v);
    }
    if (hit) matched.push(opt);
  }

  if (matched.length === 0) {
    const requested = wantSpecs ? JSON.stringify(specs) : JSON.stringify(wantFallback);
    throw new Error('did not find matching <option> for ' + requested);
  }

  if (el.multiple) {
    const matchedSet = new Set(matched);
    for (const opt of opts) {
      opt.selected = matchedSet.has(opt);
    }
  } else {
    el.selectedIndex = matched[0].index;
    matched[0].selected = true;
  }
  const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
  el.dispatchEvent(new win.Event('input', { bubbles: true }));
  el.dispatchEvent(new win.Event('change', { bubbles: true }));
  return opts.filter(o => o.selected).map(o => o.value);
}"#;

pub const EXTRACT_OVERLAY_JS: &str = r#"(() => {
  const nextPortal = document.querySelector('nextjs-portal');
  if (nextPortal && nextPortal.shadowRoot) {
    const body = nextPortal.shadowRoot.querySelector('[data-nextjs-dialog-body]') ||
                 nextPortal.shadowRoot.querySelector('[data-nextjs-toast]');
    const txt = body?.innerText?.trim();
    if (txt) return { framework: 'nextjs', message: txt.slice(0, 800) };
  }
  const viteOverlay = document.querySelector('vite-error-overlay');
  if (viteOverlay && viteOverlay.shadowRoot) {
    const txt = viteOverlay.shadowRoot.textContent?.trim();
    if (txt) return { framework: 'vite', message: txt.slice(0, 800) };
  }
  return null;
})()"#;

pub const CAPTURE_PAGE_STATE_JS: &str = r#"(() => {
  const ls = {};
  try {
    for (let i = 0; i < localStorage.length; i++) {
      const k = localStorage.key(i);
      ls[k] = localStorage.getItem(k);
    }
  } catch (_) {}
  const ss = {};
  try {
    for (let i = 0; i < sessionStorage.length; i++) {
      const k = sessionStorage.key(i);
      ss[k] = sessionStorage.getItem(k);
    }
  } catch (_) {}

  const drafts = [];
  document.querySelectorAll('input, textarea, select').forEach(el => {
    const t = (el.type || '').toLowerCase();
    if (t === 'password' || t === 'file' || t === 'hidden' || t === 'submit' || t === 'button') return;
    let sel = '';
    if (el.id) sel = `#${CSS.escape(el.id)}`;
    else if (el.name) sel = `${el.tagName.toLowerCase()}[name="${CSS.escape(el.name)}"]`;
    else return;
    if (t === 'checkbox' || t === 'radio') {
      drafts.push({ selector: sel, value: null, checked: !!el.checked });
    } else if (el.value) {
      drafts.push({ selector: sel, value: el.value, checked: null });
    }
  });

  const hasFile = Array.from(document.querySelectorAll('input[type="file"]'))
    .some(el => el.files && el.files.length > 0);

  return {
    origin: location.origin,
    local_storage: ls,
    session_storage: ss,
    window_x: window.scrollX || 0,
    window_y: window.scrollY || 0,
    form_drafts: drafts,
    dirty_live_state_warning: hasFile
  };
})()"#;

pub fn build_storage_init_script(snapshots: &[OriginStorageSnapshot]) -> String {
    let payload = json!(snapshots);
    format!(
        r#"(() => {{
  const snapshots = {payload};
  const origin = window.location.origin;
  const match = snapshots.find(s => s.origin === origin);
  if (!match) return;
  try {{
    for (const [k, v] of Object.entries(match.local_storage || {{}})) {{
      window.localStorage.setItem(k, v);
    }}
  }} catch (_) {{}}
  try {{
    for (const [k, v] of Object.entries(match.session_storage || {{}})) {{
      window.sessionStorage.setItem(k, v);
    }}
  }} catch (_) {{}}
}})();"#
    )
}

pub fn build_restore_drafts_js(scroll_x: f64, scroll_y: f64, drafts: &[FormFieldDraft]) -> String {
    let payload = json!(drafts);
    format!(
        r#"(() => {{
  window.scrollTo({scroll_x}, {scroll_y});
  const drafts = {payload};
  for (const d of drafts) {{
    const el = document.querySelector(d.selector);
    if (!el) continue;
    if (typeof d.checked === 'boolean') {{
      el.checked = d.checked;
      el.dispatchEvent(new Event('change', {{ bubbles: true }}));
    }} else if (typeof d.value === 'string') {{
      const proto = el.tagName === 'TEXTAREA'
        ? HTMLTextAreaElement.prototype
        : el.tagName === 'SELECT'
          ? HTMLSelectElement.prototype
          : HTMLInputElement.prototype;
      const desc = Object.getOwnPropertyDescriptor(proto, 'value');
      if (desc && desc.set) desc.set.call(el, d.value);
      else el.value = d.value;
      el.dispatchEvent(new Event('input', {{ bubbles: true }}));
      el.dispatchEvent(new Event('change', {{ bubbles: true }}));
    }}
  }}
}})();"#
    )
}
