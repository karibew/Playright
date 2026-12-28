use crate::{FormFieldDraft, OriginStorageSnapshot};
use serde_json::json;

const POSITIONAL_PSEUDOS: &[&str] = &[
    ":nth-of-type(",
    ":nth-child(",
    ":nth-last-of-type(",
    ":nth-last-child(",
    ":first-child",
    ":last-child",
    ":first-of-type",
    ":last-of-type",
];

fn has_top_level_comma(css: &str) -> bool {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut br: usize = 0;
    let mut pr: usize = 0;
    for ch in css.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '[' => br += 1,
            ']' => br = br.saturating_sub(1),
            '(' => pr += 1,
            ')' => pr = pr.saturating_sub(1),
            ',' if br == 0 && pr == 0 => return true,
            _ => {}
        }
    }
    false
}

fn has_positional_pseudo(css: &str) -> bool {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut br: usize = 0;
    let bytes = css.as_bytes();
    for (idx, ch) in css.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '[' => br += 1,
            ']' => br = br.saturating_sub(1),
            ':' if br == 0 => {
                let tail = &css[idx..];
                for pseudo in POSITIONAL_PSEUDOS {
                    if tail.len() >= pseudo.len()
                        && tail[..pseudo.len()].eq_ignore_ascii_case(pseudo)
                    {
                        let end = idx + pseudo.len();
                        let boundary = pseudo.ends_with('(')
                            || end == bytes.len()
                            || !bytes[end].is_ascii_alphanumeric() && bytes[end] != b'-';
                        if boundary {
                            return true;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    false
}

fn first_selector_segment(css: &str) -> &str {
    let trimmed = css.trim();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut br: usize = 0;
    let mut pr: usize = 0;
    for (idx, ch) in trimmed.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '[' => br += 1,
            ']' => br = br.saturating_sub(1),
            '(' => pr += 1,
            ')' => pr = pr.saturating_sub(1),
            c if br == 0
                && pr == 0
                && (c.is_whitespace() || matches!(c, '>' | '+' | '~' | ',')) =>
            {
                return &trimmed[..idx];
            }
            _ => {}
        }
    }
    trimmed
}

fn is_stable_anchor_segment(seg: &str) -> bool {
    if seg.is_empty() || has_positional_pseudo(seg) {
        return false;
    }
    if let Some(rest) = seg.strip_prefix('#') {
        return !rest.is_empty();
    }
    const ATTR_PREFIXES: &[&str] = &[
        "[data-testid=",
        "[data-test=",
        "[data-cy=",
        "[data-qa=",
        "[data-row-id=",
        "[data-item-id=",
        "[data-key=",
        "[data-id=",
        "input[name=",
        "select[name=",
        "textarea[name=",
        "button[name=",
        "form[name=",
        "a[href=",
    ];
    ATTR_PREFIXES.iter().any(|p| seg.starts_with(p))
}

/// Returns the leading non-positional identity anchor of a CSS selector (e.g. `#row-2`,
/// `[data-testid="card-2"]`, `input[name="email"]`, `a[href="/items/42"]`), if any.
pub fn stable_css_anchor(css: &str) -> Option<&str> {
    let trimmed = css.trim();
    if trimmed.is_empty() || has_top_level_comma(trimmed) {
        return None;
    }
    let first = first_selector_segment(trimmed);
    is_stable_anchor_segment(first).then_some(first)
}

/// Whether `css` names a control by stable identity (an `#id`, test/row id attribute, form
/// `[name=...]`, safe `a[href=...]`, or a non-positional descendant of such an anchor) rather
/// than by DOM position (`:nth-of-type`, `:nth-child`, etc.).
pub fn is_stable_css_selector(css: &str) -> bool {
    stable_css_anchor(css).is_some() && !has_positional_pseudo(css)
}

/// Computes the fallback `(role, name)` pair to pass into [`build_resolve_selector_js`] when a
/// ref's live DOM node handle (`backend_node_id`) is no longer attached (document reloaded or
/// node replaced). Returns `None` when resolution must fail immediately rather than falling back
/// to a positional CSS path.
pub fn rebound_role_for_lost_node(
    role_name: Option<(&str, &str)>,
    fallback_css: Option<&str>,
    text_query: Option<&str>,
) -> Option<Option<(String, String)>> {
    match role_name {
        Some((role, name)) => {
            if role.ends_with("[bound]")
                || role.ends_with("[bound-css]")
                || role.ends_with("[bound-anchor]")
            {
                Some(Some((role.to_string(), name.to_string())))
            } else if let Some(base) = role.strip_suffix("[rebind-css]") {
                if fallback_css.is_some_and(is_stable_css_selector) {
                    Some(Some((format!("{base}[bound-css]"), name.to_string())))
                } else {
                    None
                }
            } else if let Some(base) = role.strip_suffix("[rebind-anchor]") {
                if fallback_css.and_then(stable_css_anchor).is_some() && !name.is_empty() {
                    Some(Some((format!("{base}[bound-anchor]"), name.to_string())))
                } else {
                    None
                }
            } else {
                Some(Some((format!("{role}[bound]"), name.to_string())))
            }
        }
        None => {
            if text_query.is_none() {
                if fallback_css.is_some_and(is_stable_css_selector) {
                    Some(None)
                } else {
                    None
                }
            } else {
                Some(None)
            }
        }
    }
}

/// Zero-global main-world password-toggle and closed-shadow-host tracker.
///
/// Holds all state inside a private IIFE closure with uncurried built-ins (leaving zero
/// `window.__pr_*` properties detectable by page scripts) and relays DOM element references
/// to the `"playright"` isolated world via composed capture-phase DOM events.
pub const MAIN_WORLD_SECRET_TRACK_JS: &str = r#"(() => {
  try {
    const uncurry = (f) => Function.prototype.call.bind(f);
    const Str = String, WeakSetC = WeakSet, EventC = Event, defProp = Object.defineProperty;
    const wsAdd = uncurry(WeakSetC.prototype.add), wsHas = uncurry(WeakSetC.prototype.has);
    const etAdd = uncurry(EventTarget.prototype.addEventListener);
    const etDispatch = uncurry(EventTarget.prototype.dispatchEvent);
    const composedPath = uncurry(EventC.prototype.composedPath);
    const elGetAttr = uncurry(Element.prototype.getAttribute);
    const origSetAttr = Element.prototype.setAttribute;
    const origRemoveAttr = Element.prototype.removeAttribute;
    const origAttach = Element.prototype.attachShadow;
    const sLower = uncurry(String.prototype.toLowerCase);
    const nodeConnDesc = Object.getOwnPropertyDescriptor(Node.prototype, 'isConnected');
    const isConn = nodeConnDesc && nodeConnDesc.get ? uncurry(nodeConnDesc.get) : () => true;
    const tagDesc = Object.getOwnPropertyDescriptor(Element.prototype, 'tagName');
    const getTag = tagDesc && tagDesc.get ? uncurry(tagDesc.get) : () => '';
    const qsa = uncurry(DocumentFragment.prototype.querySelectorAll);
    const pwSeen = new WeakSetC();
    const openSeen = new WeakSetC();
    const closedSeen = new WeakSetC();
    const isPw = (el) => {
      try { return !!el && getTag(el) === 'INPUT' && sLower(Str(elGetAttr(el, 'type') || '')) === 'password'; }
      catch (_) { return false; }
    };
    const notify = (el) => {
      try {
        wsAdd(pwSeen, el);
        if (isConn(el)) etDispatch(el, new EventC('__pr_pw_mark', { bubbles: true, composed: true }));
      } catch (_) {}
    };
    const notifyOpen = (el) => {
      try {
        wsAdd(openSeen, el);
        if (isConn(el)) etDispatch(el, new EventC('__pr_open_host', { bubbles: true, composed: true }));
      } catch (_) {}
    };
    const notifyClosed = (el) => {
      try {
        wsAdd(closedSeen, el);
        if (isConn(el)) etDispatch(el, new EventC('__pr_closed_host', { bubbles: true, composed: true }));
      } catch (_) {}
    };
    if (typeof origSetAttr === 'function') {
      Element.prototype.setAttribute = function setAttribute(name, val) {
        const hit = this && getTag(this) === 'INPUT' && sLower(Str(name || '')) === 'type'
          && (isPw(this) || sLower(Str(val || '')) === 'password');
        const r = origSetAttr.apply(this, arguments);
        if (hit) notify(this);
        return r;
      };
    }
    if (typeof origRemoveAttr === 'function') {
      Element.prototype.removeAttribute = function removeAttribute(name) {
        const hit = this && getTag(this) === 'INPUT' && sLower(Str(name || '')) === 'type' && isPw(this);
        const r = origRemoveAttr.apply(this, arguments);
        if (hit) notify(this);
        return r;
      };
    }
    const typeDesc = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'type');
    if (typeDesc && typeDesc.set) {
      defProp(HTMLInputElement.prototype, 'type', {
        configurable: true,
        enumerable: typeDesc.enumerable,
        get: typeDesc.get,
        set(v) {
          const hit = isPw(this) || sLower(Str(v || '')) === 'password';
          const r = typeDesc.set.call(this, v);
          if (hit) notify(this);
          return r;
        },
      });
    }
    if (typeof origAttach === 'function') {
      Element.prototype.attachShadow = function attachShadow(init) {
        const sr = origAttach.apply(this, arguments);
        if (init && init.mode === 'open') {
          if (this) notifyOpen(this);
          try {
            const list = qsa(sr, 'input[type="password" i]');
            for (let i = 0; i < list.length; i++) notify(list[i]);
          } catch (_) {}
        } else if (init && init.mode === 'closed' && this) {
          notifyClosed(this);
        }
        return sr;
      };
    }
    const onInteract = (e) => {
      try {
        const path = composedPath(e);
        const t = path && path[0];
        if (t && (wsHas(pwSeen, t) || isPw(t))) notify(t);
        if (path) {
          for (let i = 0; i < path.length; i++) {
            if (wsHas(openSeen, path[i])) notifyOpen(path[i]);
            if (wsHas(closedSeen, path[i])) notifyClosed(path[i]);
          }
        }
      } catch (_) {}
    };
    etAdd(window, 'focusin', onInteract, true);
    etAdd(window, 'mousedown', onInteract, true);
  } catch (_) {}
})();"#;

/// Isolated `"playright"` world bootstrap for Smart Settle mutation tracking, native timer
/// preservation, and secret/closed-shadow-host tracking relayed from the main world.
pub const PLAYRIGHT_WORLD_BOOTSTRAP_JS: &str = r#"(() => {
  if (window.__pr_bootstrapped) return;
  window.__pr_bootstrapped = true;
  const nativeNow = performance.now.bind(performance);
  Object.defineProperty(window, '__pr_native', {
    value: Object.freeze({
      setTimeout: window.setTimeout.bind(window),
      clearTimeout: window.clearTimeout.bind(window),
      requestAnimationFrame: typeof window.requestAnimationFrame === 'function'
        ? window.requestAnimationFrame.bind(window) : undefined,
      now: nativeNow,
    }),
    enumerable: false,
  });
  window.__pr_last_mutation = nativeNow();
  const seen = (window.__prSecretSeen = window.__prSecretSeen || new WeakSet());
  const roots = (window.__prSecretRoots = window.__prSecretRoots || new WeakSet());
  const closedHosts = (window.__prClosedShadowHosts = window.__prClosedShadowHosts || new WeakSet());
  const isPwInput = (n) => n && n.nodeType === 1 && n.tagName === 'INPUT' && (n.getAttribute('type') || '').toLowerCase() === 'password';
  window.addEventListener('__pr_pw_mark', (e) => {
    try {
      const n = e.composedPath ? e.composedPath()[0] : e.target;
      if (n && n.nodeType === 1) seen.add(n);
    } catch (_) {}
  }, true);
  window.addEventListener('__pr_open_host', (e) => {
    try {
      const n = e.composedPath ? e.composedPath()[0] : e.target;
      if (n && n.nodeType === 1 && n.shadowRoot) watchSecretRoot(n.shadowRoot, true);
    } catch (_) {}
  }, true);
  window.addEventListener('__pr_closed_host', (e) => {
    try {
      const n = e.composedPath ? e.composedPath()[0] : e.target;
      if (n && n.nodeType === 1) closedHosts.add(n);
    } catch (_) {}
  }, true);
  const scanDeclarativeShadows = (root) => {
    try {
      const walker = document.createTreeWalker(root, 1);
      for (let el = walker.nextNode(); el; el = walker.nextNode()) {
        if (el.shadowRoot) watchSecretRoot(el.shadowRoot, true);
      }
    } catch (_) {}
  };
  const sweepSecretNode = (node, scanShadows) => {
    try {
      if (isPwInput(node)) seen.add(node);
      if (node.shadowRoot) watchSecretRoot(node.shadowRoot, true);
      if (node.querySelectorAll && (node.nodeType !== 1 || node.firstElementChild)) {
        const pws = node.querySelectorAll('input[type="password" i]');
        for (let i = 0; i < pws.length; i++) seen.add(pws[i]);
      }
      if (scanShadows || node.firstElementChild) scanDeclarativeShadows(node);
    } catch (_) {}
  };
  const watchSecretRoot = (root, scanShadows) => {
    if (!root) return;
    if (!roots.has(root)) {
      roots.add(root);
      try {
        new MutationObserver((records) => {
          for (const r of records) {
            if (r.type === 'attributes') {
              if ((r.oldValue || '').toLowerCase() === 'password' || isPwInput(r.target)) seen.add(r.target);
            } else {
              for (let i = 0; i < r.addedNodes.length; i++) {
                const n = r.addedNodes[i];
                if (n && n.nodeType === 1) sweepSecretNode(n, false);
              }
            }
          }
        }).observe(root, {
          subtree: true, childList: true, attributes: true, attributeFilter: ['type'], attributeOldValue: true,
        });
      } catch (_) {}
    }
    sweepSecretNode(root, !!scanShadows);
  };
  const touch = () => { window.__pr_last_mutation = nativeNow(); };
  const bindObserver = () => {
    watchSecretRoot(document, true);
    const target = document.documentElement || document;
    if (!target) return;
    if (window.__pr_observer && window.__pr_observer_root === target) return;
    if (window.__pr_observer && typeof window.__pr_observer.disconnect === 'function') {
      try { window.__pr_observer.disconnect(); } catch (_) {}
    }
    const obs = new MutationObserver(touch);
    obs.observe(target, { childList: true, subtree: true, attributes: true, characterData: true });
    window.__pr_observer = obs;
    window.__pr_observer_root = target;
    window.__pr_last_mutation = nativeNow();
  };
  window.addEventListener('__pr_doc_rebuilt', () => { try { bindObserver(); } catch (_) {} }, true);
  if (document.documentElement) {
    bindObserver();
  } else {
    document.addEventListener('DOMContentLoaded', bindObserver, { once: true });
  }
})();"#;

/// Settle probe: last DOM mutation timestamp plus the number of running *finite* animations
/// (entrance fades/slides <= 2.5s). Infinite animations (spinners, WebGL loops) are excluded so
/// they can never stall settling.
pub const SETTLE_PROBE_JS: &str = r#"(() => {
  const nowFn = () => (window.__pr_native ? window.__pr_native.now() : performance.now());
  try {
    const target = document.documentElement || document;
    if (target && window.__pr_observer_root !== target && typeof MutationObserver === 'function') {
      if (window.__pr_observer && typeof window.__pr_observer.disconnect === 'function') {
        try { window.__pr_observer.disconnect(); } catch (_) {}
      }
      const obs = new MutationObserver(() => { window.__pr_last_mutation = nowFn(); });
      obs.observe(target, { childList: true, subtree: true, attributes: true, characterData: true });
      window.__pr_observer = obs;
      window.__pr_observer_root = target;
      if (!window.__pr_last_mutation) window.__pr_last_mutation = nowFn();
    }
  } catch (_) {}
  let anims = 0;
  try {
    if (document.getAnimations) {
      for (const a of document.getAnimations()) {
        if (a.playState !== 'running') continue;
        const eff = a.effect && a.effect.getComputedTiming ? a.effect.getComputedTiming() : null;
        if (!eff) continue;
        if (eff.iterations === Infinity || !Number.isFinite(eff.endTime)) continue;
        if (eff.endTime > 0 && eff.endTime <= 2500) anims++;
      }
    }
  } catch (_) {}
  return { last: window.__pr_last_mutation || 0, now: nowFn(), anims };
})()"#;

/// Count-only variant of [`SETTLE_PROBE_JS`] for engines whose host reports mutation timing itself.
pub const FINITE_ANIMATIONS_JS: &str = r#"(() => {
  let anims = 0;
  try {
    if (document.getAnimations) {
      for (const a of document.getAnimations()) {
        if (a.playState !== 'running') continue;
        const eff = a.effect && a.effect.getComputedTiming ? a.effect.getComputedTiming() : null;
        if (!eff) continue;
        if (eff.iterations === Infinity || !Number.isFinite(eff.endTime)) continue;
        if (eff.endTime > 0 && eff.endTime <= 2500) anims++;
      }
    }
  } catch (_) {}
  return anims;
})()"#;

/// Promise resolving after `count` animation frames, hard-bounded by a timer (~34ms per frame)
/// so it settles promptly even when `requestAnimationFrame` is throttled or suspended.
pub fn build_wait_for_raf_js(count: u8) -> String {
    let bound_ms = (count as u64 * 34).max(34);
    format!(
        "new Promise(resolve => {{ let n = {count}; let done = false; const finish = () => {{ if (!done) {{ done = true; resolve(true); }} }}; (window.__pr_native ? window.__pr_native.setTimeout : setTimeout)(finish, {bound_ms}); const tick = () => {{ if (--n <= 0) finish(); else ((window.__pr_native && window.__pr_native.requestAnimationFrame) || requestAnimationFrame)(tick); }}; if (typeof requestAnimationFrame === 'function') ((window.__pr_native && window.__pr_native.requestAnimationFrame) || requestAnimationFrame)(tick); }})"
    )
}

/// Marker error message returned by [`build_set_content_js`] when the requested lifecycle event
/// (`DOMContentLoaded` or `load`) does not fire within `timeout_ms`.
pub const SET_CONTENT_TIMEOUT_MARKER: &str = "__PR_SET_CONTENT_TIMEOUT__";

/// Builds the page-world async script that implements Playwright's `page.setContent(html, opts)`.
///
/// Uses `window.stop(); document.open(); ... document.write(html); document.close()` (matching
/// Playwright's own implementation): preserves the current page URL, executes scripts, loads
/// stylesheets/images/iframes, and waits for `"commit"`, `"domcontentloaded"`, or `"load"`.
pub fn build_set_content_js(html: &str, wait_until: &str, timeout_ms: u64) -> String {
    let html_json = serde_json::to_string(html).unwrap_or_else(|_| "\"\"".to_string());
    let wait_json = serde_json::to_string(wait_until).unwrap_or_else(|_| "\"load\"".to_string());
    let marker_json = serde_json::to_string(SET_CONTENT_TIMEOUT_MARKER)
        .unwrap_or_else(|_| "\"__PR_SET_CONTENT_TIMEOUT__\"".to_string());
    format!(
        r#"(async () => {{
  const html = {html_json};
  const waitUntil = {wait_json};
  const timeoutMs = {timeout_ms};
  const nativeSetTimeout = (window.__pr_native && window.__pr_native.setTimeout) || setTimeout;
  const nativeClearTimeout = (window.__pr_native && window.__pr_native.clearTimeout) || clearTimeout;
  const nativeNow = (window.__pr_native && window.__pr_native.now) || (() => performance.now());
  try {{ window.stop(); }} catch (_) {{}}
  try {{
    if (window.__pr_observer && typeof window.__pr_observer.disconnect === 'function') {{
      window.__pr_observer.disconnect();
      window.__pr_observer = null;
    }}
  }} catch (_) {{}}
  document.open();
  const loaded = new Promise((resolve, reject) => {{
    if (waitUntil === 'commit') {{
      resolve();
      return;
    }}
    let done = false;
    let timer = null;
    const finish = () => {{
      if (done) return;
      done = true;
      if (timer !== null) {{
        try {{ nativeClearTimeout(timer); }} catch (_) {{}}
      }}
      resolve();
    }};
    if (timeoutMs > 0) {{
      timer = nativeSetTimeout(() => {{
        if (done) return;
        done = true;
        try {{ window.stop(); }} catch (_) {{}}
        reject(new Error({marker_json}));
      }}, timeoutMs);
    }}
    if (waitUntil === 'domcontentloaded') {{
      document.addEventListener('DOMContentLoaded', finish, {{ once: true }});
    }} else {{
      window.addEventListener('load', finish, {{ once: true }});
    }}
  }});
  document.write(html);
  document.close();
  try {{
    if (window.__pr_bootstrapped) {{
      const target = document.documentElement || document;
      if (target && typeof MutationObserver === 'function') {{
        const obs = new MutationObserver(() => {{ window.__pr_last_mutation = nativeNow(); }});
        obs.observe(target, {{ childList: true, subtree: true, attributes: true, characterData: true }});
        window.__pr_observer = obs;
        window.__pr_last_mutation = nativeNow();
      }}
    }}
    document.dispatchEvent(new Event('__pr_doc_rebuilt', {{ bubbles: true, composed: true }}));
  }} catch (_) {{}}
  await loaded;
  return true;
}})()"#
    )
}

/// Bounded pre-scroll for full-page captures: walks the page top to bottom so
/// `IntersectionObserver` / lazy sections reveal themselves, then restores the scroll position.
pub const FULL_PAGE_PRESCROLL_JS: &str = r#"(async () => {
  const root = document.documentElement;
  const se = document.scrollingElement || root;
  if (!root || !se) return { stops: 0 };
  const docHeight = Math.max(se.scrollHeight, root.scrollHeight, document.body ? document.body.scrollHeight : 0);
  if (docHeight <= window.innerHeight + 40) return { stops: 0 };
  const origX = window.scrollX, origY = window.scrollY;
  const origBehavior = root.style.scrollBehavior;
  root.style.scrollBehavior = 'auto';
  try {
    document.querySelectorAll('img[loading="lazy"]').forEach(img => { img.loading = 'eager'; });
  } catch (_) {}
  const pause = (ms) => new Promise(r => (window.__pr_native ? window.__pr_native.setTimeout : setTimeout)(r, ms));
  const step = Math.max(200, Math.floor(window.innerHeight * 0.85));
  const started = (window.__pr_native ? window.__pr_native.now() : performance.now());
  let stops = 0;
  try {
    for (let y = 0; y < docHeight && stops < 16 && (window.__pr_native ? window.__pr_native.now() : performance.now()) - started < 1200; y += step) {
      window.scrollTo(origX, y);
      stops++;
      await pause(60);
    }
    if (stops < 16 && (window.__pr_native ? window.__pr_native.now() : performance.now()) - started < 1200) {
      window.scrollTo(origX, docHeight);
      await pause(60);
    }
  } finally {
    window.scrollTo(origX, origY);
    root.style.scrollBehavior = origBehavior;
  }
  await pause(150);
  return { stops };
})()"#;

/// Version tag stamped on `globalThis.__prDomHelpers.v` inside the `"playright"` isolated world.
pub const DOM_HELPERS_VERSION: u32 = 1;

/// Single-pass interactive DOM/ShadowDOM/iframe extractor storing `window.__pr_last_nodes` for backendNodeId binding.
pub fn build_extract_interactive_js(full_page: bool, max_badges: usize) -> String {
    format!(
        "({})({full_page}, {max_badges}, false)",
        extract_interactive_fn_js()
    )
}

/// Same as [`build_extract_interactive_js`], plus assigns per-document DOM node IDs in
/// `window.__pr_el_ids` / `window.__pr_node_map` so engines without CDP `backendNodeId`
/// (WebKit) still have real node identity and detect same-URL reloads.
pub fn build_extract_interactive_with_node_ids_js(full_page: bool, max_badges: usize) -> String {
    format!(
        "({})({full_page}, {max_badges}, true)",
        extract_interactive_fn_js()
    )
}

/// Compact ~155-byte stub invoking pre-installed `globalThis.__prDomHelpers.extractInteractive(...)`
/// in the `"playright"` isolated world, returning `LOCATOR_RUNTIME_SENTINEL` if the world needs
/// bootstrap self-healing.
pub fn build_extract_interactive_stub_js(
    full_page: bool,
    max_badges: usize,
    assign_js_node_ids: bool,
) -> String {
    format!(
        "(() => {{ const h = globalThis.__prDomHelpers; return (!h || h.v !== {DOM_HELPERS_VERSION}) ? \"{}\" : h.extractInteractive({full_page}, {max_badges}, {assign_js_node_ids}); }})()",
        crate::locator_js::LOCATOR_RUNTIME_SENTINEL,
    )
}

fn extract_interactive_fn_js() -> &'static str {
    static JS: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!(
            r#"function(FULL_PAGE, MAX_BADGES, ASSIGN_JS_NODE_IDS) {{
  const VW = window.innerWidth || 1280;
  const VH = window.innerHeight || 720;
  const __prIsSecret = {SECRET_FIELD_FN_JS};

  const INTERACTIVE_TAGS = new Set(['BUTTON', 'INPUT', 'SELECT', 'TEXTAREA', 'SUMMARY']);
{ROLE_INFERENCE_JS}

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

  // Extraction lists weak candidates (cursor:pointer div…) as buttons.
  function inferRole(el) {{ return semanticRole(el) || 'button'; }}

  function accessibleName(el, doc) {{
    const rootNode = (el.getRootNode && el.getRootNode()) || doc;
    const byId = (id) =>
      (rootNode && rootNode.getElementById ? rootNode.getElementById(id) : null) ||
      doc.getElementById(id);
    const labelledBy = el.getAttribute('aria-labelledby');
    if (labelledBy) {{
      const parts = labelledBy.split(/\s+/).map(id => byId(id)?.innerText?.trim()).filter(Boolean);
      if (parts.length) return parts.join(' ').slice(0, 80);
    }}
    const ariaLabel = el.getAttribute('aria-label');
    if (ariaLabel && ariaLabel.trim()) return ariaLabel.trim().slice(0, 80);
    if (el.id) {{
      const sel = `label[for="${{CSS.escape(el.id)}}"]`;
      const lbl = (rootNode && rootNode.querySelector ? rootNode.querySelector(sel) : null) || doc.querySelector(sel);
      const lblText = lbl ? withPseudoText(lbl, lbl.innerText).replace(/\s+/g, ' ').trim() : '';
      if (lblText) return lblText.slice(0, 80);
    }}
    const closestLbl = el.closest('label');
    if (closestLbl) {{
      const clone = closestLbl.cloneNode(true);
      clone.querySelectorAll('input,select,textarea').forEach(n => n.remove());
      const txt = withPseudoText(closestLbl, clone.innerText).replace(/\s+/g, ' ').trim();
      if (txt) return txt.slice(0, 80);
    }}
    for (const attr of ['placeholder', 'title', 'alt']) {{
      const v = el.getAttribute(attr);
      if (v && v.trim()) return v.trim().slice(0, 80);
    }}
    if (el.tagName === 'INPUT' && ['submit', 'button', 'reset'].includes((el.type || '').toLowerCase()) && el.value) {{
      return el.value.trim().slice(0, 80);
    }}
    const txt = withPseudoText(el, el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim();
    return txt.slice(0, 80);
  }}

  const STABLE_ATTRS = ['data-testid', 'data-test', 'data-cy', 'data-qa'];
  const ANCHOR_ATTRS = ['data-testid', 'data-test', 'data-cy', 'data-qa', 'data-row-id', 'data-item-id', 'data-key', 'data-id'];

  function safeAttrVal(v, maxLen) {{
    if (!v || v.length > maxLen || /[\r\n\t]/.test(v)) return null;
    return v;
  }}

  function safeHrefVal(raw) {{
    if (!raw || raw.length > 120) return null;
    if (/[\s?@=&]/.test(raw)) return null;
    if (/^(?:javascript|data|blob|vbscript):/i.test(raw)) return null;
    const secretPrefixRe = /^(?:sk_live_|sk_test_|rk_live_|rk_test_|pk_live_|pk_test_|whsec_|cs_live_|cs_test_|tok_|ghp_|gho_|ghu_|ghs_|ghr_|github_pat_|npm_|shpat_|shpca_|shppa_|shpss_|glpat-|xox[bpoars]-|pypi-|AKIA|ASIA)/;
    const capSegRe = /^(?:reset|verify|invite|token|auth|oauth|magic|secret|confirm|activate|recover|share|claim|redeem|password|passcode|otp|key|keys|voucher|coupon)s?$/i;
    for (const seg of raw.split(/[\/#]/)) {{
      if (!seg) continue;
      if (secretPrefixRe.test(seg) || capSegRe.test(seg)) return null;
      if (seg.length >= 16 && /[A-Za-z]/.test(seg) && /[0-9]/.test(seg)) return null;
    }}
    return raw;
  }}

  function directStableSelector(el, uniqueInScope) {{
    for (const attr of STABLE_ATTRS) {{
      const v = safeAttrVal(el.getAttribute(attr), 80);
      if (v) {{
        const sel = `[${{attr}}="${{CSS.escape(v)}}"]`;
        if (uniqueInScope(sel)) return sel;
      }}
    }}
    if (el.id && safeAttrVal(el.id, 80)) {{
      const sel = `#${{CSS.escape(el.id)}}`;
      if (uniqueInScope(sel)) return sel;
    }}
    const tag = el.tagName.toLowerCase();
    if (tag === 'input' || tag === 'select' || tag === 'textarea' || tag === 'button') {{
      const nm = safeAttrVal(el.getAttribute('name'), 80);
      if (nm) {{
        const sel = `${{tag}}[name="${{CSS.escape(nm)}}"]`;
        if (uniqueInScope(sel)) return sel;
        if (tag === 'input') {{
          const t = (el.getAttribute('type') || '').toLowerCase();
          // Never put user-typed or secret values into a selector; only static radio/checkbox options.
          if ((t === 'radio' || t === 'checkbox') && !__prIsSecret(el)) {{
            const val = safeAttrVal(el.getAttribute('value'), 64);
            if (val) {{
              const selVal = `input[name="${{CSS.escape(nm)}}"][value="${{CSS.escape(val)}}"]`;
              if (uniqueInScope(selVal)) return selVal;
            }}
          }}
        }}
      }}
    }}
    if (tag === 'a') {{
      const href = safeHrefVal(el.getAttribute('href'));
      if (href) {{
        const sel = `a[href="${{CSS.escape(href)}}"]`;
        if (uniqueInScope(sel)) return sel;
      }}
    }}
    return null;
  }}

  function anchorSelector(cur, uniqueInScope) {{
    for (const attr of ANCHOR_ATTRS) {{
      const v = safeAttrVal(cur.getAttribute(attr), 80);
      if (v) {{
        const sel = `[${{attr}}="${{CSS.escape(v)}}"]`;
        if (uniqueInScope(sel)) return sel;
      }}
    }}
    if (cur.id && safeAttrVal(cur.id, 80)) {{
      const sel = `#${{CSS.escape(cur.id)}}`;
      if (uniqueInScope(sel)) return sel;
    }}
    if (cur.tagName === 'FORM') {{
      const nm = safeAttrVal(cur.getAttribute('name'), 80);
      if (nm) {{
        const sel = `form[name="${{CSS.escape(nm)}}"]`;
        if (uniqueInScope(sel)) return sel;
      }}
    }}
    return null;
  }}

  function buildUniqueCss(el, doc) {{
    const rootNode = (el.getRootNode && el.getRootNode()) || doc;
    const inShadow = rootNode !== doc && !!rootNode.host;
    const uniqueInScope = (sel) => {{
      try {{
        const inRoot = rootNode && rootNode.querySelectorAll ? rootNode.querySelectorAll(sel).length : 0;
        const inDoc = inShadow ? doc.querySelectorAll(sel).length : 0;
        return inRoot === 1 && inDoc === 0;
      }} catch (_) {{
        return false;
      }}
    }};
    const wrapShadow = (localSel) => {{
      if (inShadow && rootNode.host) {{
        const hostSel = buildUniqueCss(rootNode.host, doc);
        return hostSel ? `${{hostSel}} ${{localSel}}` : localSel;
      }}
      return localSel;
    }};

    const direct = directStableSelector(el, uniqueInScope);
    if (direct) return inShadow ? wrapShadow(direct) : direct;

    // Look for the nearest stable ancestor (row/card/form) and try a non-positional
    // descendant selector before falling back to an `:nth-of-type` path.
    let anc = el.parentElement;
    for (let hops = 0; anc && anc !== doc.documentElement && hops < 8; hops++) {{
      const ancSel = anchorSelector(anc, uniqueInScope);
      if (ancSel) {{
        const tag = el.tagName.toLowerCase();
        const leaves = [];
        if (tag === 'input' || tag === 'select' || tag === 'textarea' || tag === 'button') {{
          const nm = safeAttrVal(el.getAttribute('name'), 80);
          if (nm) {{
            leaves.push(`${{tag}}[name="${{CSS.escape(nm)}}"]`);
            if (tag === 'input') {{
              const t = (el.getAttribute('type') || '').toLowerCase();
              if ((t === 'radio' || t === 'checkbox') && !__prIsSecret(el)) {{
                const val = safeAttrVal(el.getAttribute('value'), 64);
                if (val) leaves.push(`input[name="${{CSS.escape(nm)}}"][value="${{CSS.escape(val)}}"]`);
              }}
            }}
          }}
        }}
        if (tag === 'a') {{
          const href = safeHrefVal(el.getAttribute('href'));
          if (href) leaves.push(`a[href="${{CSS.escape(href)}}"]`);
        }}
        if (tag === 'input') {{
          const t = safeAttrVal((el.getAttribute('type') || '').toLowerCase(), 32);
          if (t) leaves.push(`input[type="${{CSS.escape(t)}}"]`);
        }}
        leaves.push(tag);
        for (const leaf of leaves) {{
          const cand = `${{ancSel}} ${{leaf}}`;
          if (uniqueInScope(cand)) return wrapShadow(cand);
        }}
        break;
      }}
      anc = anc.parentElement;
    }}

    const parts = [];
    let cur = el;
    while (cur && cur.nodeType === 1 && cur !== doc.documentElement && parts.length < 6) {{
      if (cur !== el) {{
        const ancSel = anchorSelector(cur, uniqueInScope);
        if (ancSel) {{
          parts.unshift(ancSel);
          break;
        }}
      }}
      let part = cur.tagName.toLowerCase();
      if (cur.id) {{
        part = `#${{CSS.escape(cur.id)}}`;
        parts.unshift(part);
        break;
      }}
      const parent = cur.parentElement;
      const siblingsHost = parent || (cur.parentNode && cur.parentNode.nodeType === 11 ? cur.parentNode : null);
      if (siblingsHost && siblingsHost.children) {{
        const sameTag = Array.from(siblingsHost.children).filter(c => c.tagName === cur.tagName);
        if (sameTag.length > 1) {{
          const idx = sameTag.indexOf(cur) + 1;
          part += `:nth-of-type(${{idx}})`;
        }}
      }}
      parts.unshift(part);
      cur = parent;
    }}
    return wrapShadow(parts.join(' > '));
  }}

  const FIELD_TAGS = new Set(['INPUT', 'SELECT', 'TEXTAREA']);
  // 'strong' = a real action (link/button), 'field' = a form control that is always its own
  // target, 'weak' = only looks clickable (tabindex / inherited cursor:pointer).
  function candidateKind(el) {{
    if (el.nodeType !== 1) return null;
    const tag = el.tagName;
    if (tag === 'A' && el.hasAttribute('href')) return 'strong';
    if (tag === 'BUTTON' || tag === 'SUMMARY') return 'strong';
    if (FIELD_TAGS.has(tag)) {{
      const t = (el.type || '').toLowerCase();
      if (tag === 'INPUT' && t === 'hidden') return null;
      if (tag === 'INPUT' && (t === 'submit' || t === 'button' || t === 'reset')) return 'strong';
      return 'field';
    }}
    const role = (el.getAttribute('role') || '').trim().toLowerCase();
    if (INTERACTIVE_ROLES.has(role)) return (role === 'button' || role === 'link') ? 'strong' : 'field';
    if (el.isContentEditable) return 'field';
    const tabIdx = el.getAttribute('tabindex');
    if (tabIdx !== null && tabIdx !== '-1') return 'weak';
    if (getComputedStyle(el).cursor === 'pointer') {{
      const hasInteractiveChild = el.querySelector('a,button,input,select,textarea,[role="button"]');
      if (!hasInteractiveChild && (el.innerText || el.getAttribute('aria-label') || '').trim().length > 0) {{
        return 'weak';
      }}
    }}
    return null;
  }}

  const items = [];
  function walkRoot(root, doc, offsetX, offsetY, clipRect) {{
    const viewWin = doc.defaultView || window;
    const walker = doc.createTreeWalker(root, NodeFilter.SHOW_ELEMENT);
    let node = walker.currentNode;
    while (node) {{
      const kind = candidateKind(node);
      if (kind) {{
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
            if (__prIsSecret(node) || t === 'password') {{
              value = node.value ? '••••' : '';
            }} else if (t !== 'checkbox' && t !== 'radio' && t !== 'submit' && t !== 'button') {{
              value = node.value ?? '';
            }}
          }} else if (node.tagName === 'TEXTAREA' || node.tagName === 'SELECT') {{
            value = __prIsSecret(node) ? (node.value ? '••••' : '') : (node.value ?? '');
          }}
          let checked = null;
          if (role === 'checkbox' || role === 'radio' || role === 'switch') {{
            checked = typeof node.checked === 'boolean'
              ? node.checked
              : node.getAttribute('aria-checked') === 'true';
          }}
          items.push({{
            el: node,
            kind,
            meta: {{
              role,
              name: (() => {{
                const nm = accessibleName(node, doc);
                // An editable region is named by its own content: do not echo a secret one.
                if (!node.isContentEditable || !nm) return nm;
                const norm = (t) => (t || '').replace(/\s+/g, ' ').trim();
                if (norm(nm) !== norm(node.innerText)) return nm;
                return __prIsSecret(node) ? '' : nm;
              }})(),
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

  // Collapse nested candidates that describe the same control (`<a><span>Label</span></a>`,
  // icon buttons inside a link, text leaves inheriting cursor:pointer) into one ref, while
  // keeping genuinely distinct actions and form fields nested in clickable cards.
  const keptByEl = new Map();
  const deduped = [];
  for (const item of items) {{
    let anc = null;
    let cur = item.el.parentNode || item.el.host || null;
    for (let hops = 0; cur && hops < 64; hops++) {{
      const found = keptByEl.get(cur);
      if (found) {{ anc = found; break; }}
      cur = cur.parentNode || cur.host || null;
    }}
    let drop = false;
    if (anc && item.kind !== 'field') {{
      const aArea = Math.max(1, anc.meta.width * anc.meta.height);
      const covers = (item.meta.width * item.meta.height) / aArea >= 0.6;
      const cName = item.meta.name.trim().toLowerCase();
      const aName = anc.meta.name.trim().toLowerCase();
      if (anc.kind === 'strong') {{
        drop = item.kind === 'weak' || covers || cName === '' || cName === aName;
      }} else if (anc.kind === 'weak') {{
        // Rows of a focusable list/menu are distinct targets: only fold a child that is
        // the container itself in disguise.
        drop = item.kind === 'weak' && (covers || cName === '' || cName === aName);
      }}
    }}
    if (!drop) {{
      keptByEl.set(item.el, item);
      deduped.push(item);
    }}
  }}
  items.length = 0;
  items.push(...deduped);

  items.sort((a, b) => {{
    const rowA = Math.floor(a.meta.y / 12);
    const rowB = Math.floor(b.meta.y / 12);
    if (rowA !== rowB) return rowA - rowB;
    return a.meta.x - b.meta.x;
  }});

  const capped = items.slice(0, MAX_BADGES);
  window.__pr_last_nodes = capped.map(x => x.el);
  if (ASSIGN_JS_NODE_IDS) {{
    const elIds = (window.__pr_el_ids = window.__pr_el_ids || new WeakMap());
    const nodeMap = (window.__pr_node_map = window.__pr_node_map || new Map());
    if (!window.__pr_node_base) {{
      window.__pr_node_base = (Math.floor(Math.random() * 8000000) + 1) * 1000000;
      window.__pr_node_seq = 0;
    }}
    if (nodeMap.size > 512) {{
      for (const [k, v] of nodeMap) {{
        const live = v && typeof v.deref === 'function' ? v.deref() : v;
        if (!live || !live.isConnected) nodeMap.delete(k);
      }}
    }}
    for (const item of capped) {{
      let id = elIds.get(item.el);
      if (!id) {{
        id = window.__pr_node_base + (++window.__pr_node_seq);
        elIds.set(item.el, id);
      }}
      nodeMap.set(id, typeof WeakRef === 'function' ? new WeakRef(item.el) : item.el);
      item.meta.backend_node_id = id;
    }}
  }} else if (window.__pr_cdp_bnids) {{
    const bnids = window.__pr_cdp_bnids;
    for (const item of capped) {{
      const cached = bnids.get(item.el);
      if (typeof cached === 'number') item.meta.backend_node_id = cached;
    }}
  }}
  return capped.map(x => x.meta);
}}"#
        )
    });
    JS.as_str()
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
        "({})({css_json}, {role_json}, {name_json}, {text_json})",
        resolve_selector_fn_js()
    )
}

/// Compact ~160-byte stub invoking pre-installed `globalThis.__prDomHelpers.resolveSelector(...)`
/// in the `"playright"` isolated world, returning `LOCATOR_RUNTIME_SENTINEL` if the world needs
/// bootstrap self-healing.
pub fn build_resolve_selector_stub_js(
    fallback_css: Option<&str>,
    role_name: Option<(&str, &str)>,
    text_query: Option<&str>,
) -> String {
    let css_json = serde_json::to_string(&fallback_css).unwrap_or("null".into());
    let role_json = serde_json::to_string(&role_name.map(|(r, _)| r)).unwrap_or("null".into());
    let name_json = serde_json::to_string(&role_name.map(|(_, n)| n)).unwrap_or("null".into());
    let text_json = serde_json::to_string(&text_query).unwrap_or("null".into());
    format!(
        "(() => {{ const h = globalThis.__prDomHelpers; return (!h || h.v !== {DOM_HELPERS_VERSION}) ? \"{}\" : h.resolveSelector({css_json}, {role_json}, {name_json}, {text_json}); }})()",
        crate::locator_js::LOCATOR_RUNTIME_SENTINEL,
    )
}

fn resolve_selector_fn_js() -> &'static str {
    static JS: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!(
            r#"function(css, role, accName, textQuery) {{
  window.__prAmbiguousTarget = 0;

  function allElements(root = document.body) {{
    const out = [];
    if (!root) return out;
    const doc = root.ownerDocument || document;
    const w = doc.createTreeWalker(root, NodeFilter.SHOW_ELEMENT);
    let n = w.currentNode;
    while (n) {{
      if (n.nodeType === 1) {{
        out.push(n);
        if (n.shadowRoot) out.push(...allElements(n.shadowRoot));
        if (n.tagName === 'IFRAME') {{
          try {{
            if (n.contentDocument && n.contentDocument.body) {{
              out.push(...allElements(n.contentDocument.body));
            }}
          }} catch (_) {{}}
        }}
      }}
      n = w.nextNode();
    }}
    return out;
  }}

  function splitCommaCss(sel) {{
    if (!sel || !sel.trim()) return [];
    const parts = [];
    let br = 0, pr = 0, q = '', start = 0;
    for (let i = 0; i < sel.length; i++) {{
      const c = sel[i];
      if (q) {{ if (c === '\\') i++; else if (c === q) q = ''; continue; }}
      if (c === '"' || c === "'") {{ q = c; continue; }}
      if (c === '[') {{ br++; continue; }}
      if (c === ']') {{ if (br > 0) br--; continue; }}
      if (c === '(') {{ pr++; continue; }}
      if (c === ')') {{ if (pr > 0) pr--; continue; }}
      if (br === 0 && pr === 0 && c === ',') {{
        const p = sel.slice(start, i).trim();
        if (!p) return [];
        parts.push(p);
        start = i + 1;
      }}
    }}
    const tail = sel.slice(start).trim();
    if (!tail) return [];
    parts.push(tail);
    return parts;
  }}

  function splitDescendantCss(sel) {{
    const splits = [];
    let br = 0, pr = 0, q = '';
    for (let i = 0; i < sel.length; i++) {{
      const c = sel[i];
      if (q) {{ if (c === '\\') i++; else if (c === q) q = ''; continue; }}
      if (c === '"' || c === "'") {{ q = c; continue; }}
      if (c === '[') {{ br++; continue; }}
      if (c === ']') {{ if (br > 0) br--; continue; }}
      if (c === '(') {{ pr++; continue; }}
      if (c === ')') {{ if (pr > 0) pr--; continue; }}
      if (br === 0 && pr === 0 && /\s/.test(c)) {{
        let j = i;
        while (j < sel.length && /\s/.test(sel[j])) j++;
        const prev = sel.slice(0, i).trimEnd();
        const next = sel.slice(j).trimStart();
        const prevLast = prev[prev.length - 1];
        const nextFirst = next[0];
        if (prev && next
            && prevLast !== '>' && prevLast !== '+' && prevLast !== '~' && prevLast !== ','
            && nextFirst !== '>' && nextFirst !== '+' && nextFirst !== '~' && nextFirst !== ',') {{
          splits.push([prev, next]);
        }}
        i = j - 1;
      }}
    }}
    return splits;
  }}

  const deepQueryMemo = new WeakMap();
  const deepQueryAllMemo = new WeakMap();
  const deepTreeMeta = new WeakMap();
  function getTreeMeta(base) {{
    let m = deepTreeMeta.get(base);
    if (!m) {{
      const shadows = [];
      const frames = [];
      const w = (base.ownerDocument || document).createTreeWalker(base, NodeFilter.SHOW_ELEMENT);
      let n = w.currentNode;
      while (n) {{
        if (n.nodeType === 1) {{
          if (n.shadowRoot) shadows.push(n.shadowRoot);
          if (n.tagName === 'IFRAME' || n.tagName === 'FRAME') frames.push(n);
        }}
        n = w.nextNode();
      }}
      m = {{ shadows, frames }};
      deepTreeMeta.set(base, m);
    }}
    return m;
  }}

  function deepQueryAllBranch(branchSel, root) {{
    let byRoot = deepQueryAllMemo.get(root);
    if (!byRoot) {{ byRoot = new Map(); deepQueryAllMemo.set(root, byRoot); }}
    if (byRoot.has(branchSel)) return byRoot.get(branchSel);
    const out = [];
    const seen = new Set();
    const push = (el) => {{ if (el && !seen.has(el)) {{ seen.add(el); out.push(el); }} }};
    byRoot.set(branchSel, out);
    try {{
      const direct = root.querySelectorAll(branchSel);
      for (let i = 0; i < direct.length; i++) push(direct[i]);
    }} catch (_) {{}}
    const base = root === document ? document.documentElement : root;
    if (!base) return out;
    const meta = getTreeMeta(base);
    if (meta.shadows.length > 0) {{
      for (const [hostPart, innerPart] of splitDescendantCss(branchSel)) {{
        for (const hostHit of deepQueryAllBranch(hostPart, root)) {{
          if (hostHit && hostHit.shadowRoot) {{
            for (const innerHit of deepQueryAllBranch(innerPart, hostHit.shadowRoot)) {{
              push(innerHit);
            }}
          }}
        }}
      }}
      for (const sr of meta.shadows) {{
        for (const found of deepQueryAllBranch(branchSel, sr)) push(found);
      }}
    }}
    for (const fr of meta.frames) {{
      try {{
        if (fr.contentDocument) {{
          for (const found of deepQueryAllBranch(branchSel, fr.contentDocument)) push(found);
        }}
      }} catch (_) {{}}
    }}
    return out;
  }}

  function deepQueryBranch(branchSel, root) {{
    let byRoot = deepQueryMemo.get(root);
    if (!byRoot) {{ byRoot = new Map(); deepQueryMemo.set(root, byRoot); }}
    if (byRoot.has(branchSel)) return byRoot.get(branchSel);
    byRoot.set(branchSel, null);
    try {{
      const direct = root.querySelector(branchSel);
      if (direct) {{ byRoot.set(branchSel, direct); return direct; }}
    }} catch (_) {{}}
    const base = root === document ? document.documentElement : root;
    if (!base) return null;
    const meta = getTreeMeta(base);
    if (meta.shadows.length > 0) {{
      for (const [hostPart, innerPart] of splitDescendantCss(branchSel)) {{
        for (const hostHit of deepQueryAllBranch(hostPart, root)) {{
          if (hostHit && hostHit.shadowRoot) {{
            const innerHit = deepQueryBranch(innerPart, hostHit.shadowRoot);
            if (innerHit) {{ byRoot.set(branchSel, innerHit); return innerHit; }}
          }}
        }}
      }}
      for (const sr of meta.shadows) {{
        const found = deepQueryBranch(branchSel, sr);
        if (found) {{ byRoot.set(branchSel, found); return found; }}
      }}
    }}
    for (const fr of meta.frames) {{
      try {{
        if (fr.contentDocument) {{
          const found = deepQueryBranch(branchSel, fr.contentDocument);
          if (found) {{ byRoot.set(branchSel, found); return found; }}
        }}
      }} catch (_) {{}}
    }}
    return null;
  }}

  function deepQueryAll(selector, root = document) {{
    if (!selector) return [];
    const out = [];
    const seen = new Set();
    for (const branch of splitCommaCss(selector)) {{
      for (const hit of deepQueryAllBranch(branch, root)) {{
        if (hit && !seen.has(hit)) {{ seen.add(hit); out.push(hit); }}
      }}
    }}
    return out;
  }}

  function hasPositionalPseudo(sel) {{
    const pseudos = [
      ':nth-of-type(', ':nth-child(', ':nth-last-of-type(', ':nth-last-child(',
      ':first-child', ':last-child', ':first-of-type', ':last-of-type',
    ];
    let q = '', br = 0;
    for (let i = 0; i < sel.length; i++) {{
      const c = sel[i];
      if (q) {{ if (c === '\\') i++; else if (c === q) q = ''; continue; }}
      if (c === '"' || c === "'") {{ q = c; continue; }}
      if (c === '[') {{ br++; continue; }}
      if (c === ']') {{ if (br > 0) br--; continue; }}
      if (br === 0 && c === ':') {{
        const tail = sel.slice(i).toLowerCase();
        for (const p of pseudos) {{
          if (tail.startsWith(p)) {{
            const next = tail[p.length] || '';
            if (p.endsWith('(') || !/[a-z0-9-]/i.test(next)) return true;
          }}
        }}
      }}
    }}
    return false;
  }}

  function stableCssAnchor(sel) {{
    if (typeof sel !== 'string') return null;
    const s = sel.trim();
    if (!s || splitCommaCss(s).length !== 1) return null;
    let q = '', br = 0, pr = 0, stop = s.length;
    for (let i = 0; i < s.length; i++) {{
      const c = s[i];
      if (q) {{ if (c === '\\') i++; else if (c === q) q = ''; continue; }}
      if (c === '"' || c === "'") {{ q = c; continue; }}
      if (c === '[') {{ br++; continue; }}
      if (c === ']') {{ if (br > 0) br--; continue; }}
      if (c === '(') {{ pr++; continue; }}
      if (c === ')') {{ if (pr > 0) pr--; continue; }}
      if (br === 0 && pr === 0 && (/\s/.test(c) || c === '>' || c === '+' || c === '~' || c === ',')) {{
        stop = i;
        break;
      }}
    }}
    const first = s.slice(0, stop);
    if (!first || hasPositionalPseudo(first)) return null;
    if (first.startsWith('#') && first.length > 1) return first;
    const prefixes = [
      '[data-testid=', '[data-test=', '[data-cy=', '[data-qa=',
      '[data-row-id=', '[data-item-id=', '[data-key=', '[data-id=',
      'input[name=', 'select[name=', 'textarea[name=', 'button[name=', 'form[name=',
      'a[href=',
    ];
    return prefixes.some(p => first.startsWith(p)) ? first : null;
  }}

  function isStableCss(sel) {{
    return !!stableCssAnchor(sel) && !hasPositionalPseudo(sel);
  }}

  function deepQuerySelector(selector, root = document) {{
    if (!selector) return null;
    try {{
      const direct = root.querySelector(selector);
      if (direct) return direct;
    }} catch (_) {{
      return null;
    }}
    for (const branch of splitCommaCss(selector)) {{
      const hit = deepQueryBranch(branch, root);
      if (hit) return hit;
    }}
    return null;
  }}

  const clip = (t) => (t || '').replace(/\s+/g, ' ').trim().slice(0, 80);
  // Mirrors `accessibleName` in the interactive extractor so `snap` names resolve verbatim.
  function getAccName(el) {{
    const doc = el.ownerDocument || document;
    const rootNode = el.getRootNode ? el.getRootNode() : doc;
    const byId = (id) => (rootNode && rootNode.getElementById ? rootNode.getElementById(id) : null) || doc.getElementById(id);
    const labelledBy = el.getAttribute('aria-labelledby');
    if (labelledBy) {{
      const parts = labelledBy.split(/\s+/).map(id => (byId(id)?.innerText || '').trim()).filter(Boolean);
      if (parts.length) return parts.join(' ').slice(0, 80);
    }}
    const al = el.getAttribute('aria-label');
    if (al && al.trim()) return al.trim().slice(0, 80);
    if (el.id) {{
      const esc = CSS.escape(el.id);
      const localLbl = rootNode?.querySelector ? rootNode.querySelector(`label[for="${{esc}}"]`) : null;
      const lbl = localLbl || doc.querySelector(`label[for="${{esc}}"]`);
      const lblText = lbl ? withPseudoText(lbl, lbl.innerText).replace(/\s+/g, ' ').trim() : '';
      if (lblText) return lblText.slice(0, 80);
    }}
    const closestLbl = el.closest ? el.closest('label') : null;
    if (closestLbl && closestLbl !== el) {{
      const clone = closestLbl.cloneNode(true);
      clone.querySelectorAll('input,select,textarea').forEach(n => n.remove());
      const txt = withPseudoText(closestLbl, clone.innerText || clone.textContent || '').replace(/\s+/g, ' ').trim();
      if (txt) return txt.slice(0, 80);
    }}
    for (const a of ['placeholder', 'title', 'alt']) {{
      const v = el.getAttribute(a);
      if (v && v.trim()) return v.trim().slice(0, 80);
    }}
    if (el.tagName === 'INPUT' && ['submit', 'button', 'reset'].includes((el.type || '').toLowerCase()) && el.value) {{
      return el.value.trim().slice(0, 80);
    }}
    return clip(withPseudoText(el, el.innerText || el.textContent || ''));
  }}

{ROLE_INFERENCE_JS}
  const inferRole = semanticRole;

  function isVisible(el) {{
    if (!el || !el.isConnected) return false;
    const doc = el.ownerDocument || document;
    if (el === doc.body || el === doc.documentElement) return false;
    const r = el.getBoundingClientRect();
    if (r.width < 1 || r.height < 1) return false;
    const st = (doc.defaultView || window).getComputedStyle(el);
    return st.display !== 'none' && st.visibility !== 'hidden' && parseFloat(st.opacity) > 0;
  }}

  function isInteractive(el) {{
    const tag = el.tagName;
    if (tag === 'A' && el.hasAttribute('href')) return true;
    if (tag === 'BUTTON' || tag === 'SELECT' || tag === 'TEXTAREA' || tag === 'SUMMARY') return true;
    if (tag === 'INPUT') return (el.type || '').toLowerCase() !== 'hidden';
    if (INTERACTIVE_ROLES.has((el.getAttribute('role') || '').trim().toLowerCase())) return true;
    if (el.isContentEditable) return true;
    const tabIdx = el.getAttribute('tabindex');
    if (tabIdx !== null && tabIdx !== '-1') return true;
    const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
    if (win.getComputedStyle(el).cursor === 'pointer') {{
      return !el.querySelector('a,button,input,select,textarea,[role="button"]');
    }}
    return false;
  }}

  const isRootEl = (el) => {{
    const doc = el.ownerDocument || document;
    return el === doc.body || el === doc.documentElement;
  }};

  const norm = (t) => (t || '').replace(/\s+/g, ' ').trim();
  const cssEl = css ? deepQuerySelector(css) : null;

  if (role !== null && accName !== null) {{
    // Rebound ref modes (document rebuilt by hibernation, daemon restart, or reload):
    // - `[bound]`: unique `(role, name)` at capture; match via unique stable CSS or unique `(role, name)`.
    // - `[bound-css]`: unnamed or namesake at capture; match ONLY via unique stable CSS + role + name.
    // - `[bound-anchor]`: namesake disambiguated by a unique stable ancestor; match ONLY inside that anchor.
    // - `[rebind-css]` / `[rebind-anchor]`: live-ref markers stripped when no reload occurred.
    let roleSpec = role;
    let boundOnly = false;
    let cssOnly = false;
    let anchorOnly = false;
    if (roleSpec.endsWith('[bound-css]')) {{
      boundOnly = true;
      cssOnly = true;
      roleSpec = roleSpec.slice(0, -11);
    }} else if (roleSpec.endsWith('[bound-anchor]')) {{
      boundOnly = true;
      anchorOnly = true;
      roleSpec = roleSpec.slice(0, -14);
    }} else if (roleSpec.endsWith('[bound]')) {{
      boundOnly = true;
      roleSpec = roleSpec.slice(0, -7);
    }} else if (roleSpec.endsWith('[rebind-css]')) {{
      roleSpec = roleSpec.slice(0, -12);
    }} else if (roleSpec.endsWith('[rebind-anchor]')) {{
      roleSpec = roleSpec.slice(0, -15);
    }}
    const exactOnly = roleSpec.endsWith('[exact]');
    const wantRole = exactOnly ? roleSpec.slice(0, -7) : roleSpec;
    const want = norm(accName);
    const wantLc = want.toLowerCase();
    const roleMatches = (el) => {{
      const r = inferRole(el);
      return r === wantRole || (wantRole === 'button' && r === '' && isInteractive(el));
    }};

    // `[bound-anchor]`: find the single stable ancestor and match `(wantRole, want)` inside it.
    if (anchorOnly) {{
      const anchor = stableCssAnchor(css);
      if (!anchor || want === '') return null;
      const anchors = deepQueryAll(anchor);
      if (anchors.length !== 1) {{
        if (anchors.length > 1) window.__prAmbiguousTarget = anchors.length;
        return null;
      }}
      const scoped = allElements(anchors[0]).filter(el => !isRootEl(el) && roleMatches(el));
      const describeScoped = (el) => ({{ el, name: norm(getAccName(el)), vis: isVisible(el) }});
      const described = scoped.map(describeScoped);
      for (const visOnly of [true, false]) {{
        const pool = described.filter(c => c.vis === visOnly && c.name === want);
        if (pool.length === 1) return pool[0].el;
        if (pool.length > 1) {{
          window.__prAmbiguousTarget = pool.length;
          return null;
        }}
      }}
      return null;
    }}

    // `@N` carries the element's own CSS path: when that element still bears the expected
    // name it is the target, whatever else on the page shares that name.
    // For a `[bound]` / `[bound-css]` ref, positional CSS paths are rejected; only a stable
    // identity selector that still matches a single element of the expected role and name works.
    const ownPath = isStableCss(css);
    const ownHits = ownPath ? deepQueryAll(css) : [];
    const ownOnce = ownPath && ownHits.length === 1;
    if (cssOnly) {{
      if (ownHits.length > 1) {{
        window.__prAmbiguousTarget = ownHits.length;
        return null;
      }}
      if (ownOnce && roleMatches(ownHits[0]) && norm(getAccName(ownHits[0])) === want) {{
        return ownHits[0];
      }}
      return null;
    }}
    if (boundOnly) {{
      if (ownOnce && roleMatches(ownHits[0]) && norm(getAccName(ownHits[0])) === want) {{
        return ownHits[0];
      }}
      if (want === '') {{
        if (ownHits.length > 1) window.__prAmbiguousTarget = ownHits.length;
        return null;
      }}
    }} else if (cssEl && want !== '' && norm(getAccName(cssEl)) === want) {{
      return cssEl;
    }}

    const tiers = want === ''
      ? [() => true]
      : [n => n === want, n => n.toLowerCase() === wantLc];
    if (want !== '' && !exactOnly && !css) tiers.push(n => n.toLowerCase().includes(wantLc));

    // Returns an element, or `undefined` when nothing matched, or `null` when the match is
    // ambiguous and must not be guessed.
    let ambiguousCount = 0;
    const pickFrom = (pool) => {{
      for (const tier of tiers) {{
        const m = pool.filter(c => tier(c.name));
        if (m.length === 1) return m[0].el;
        if (m.length > 1) {{
          // A bare `role=button` must designate a single control; a named match with several
          // hits defers to the CSS path when there is one, else takes the first in DOM order.
          if (want === '' || css || boundOnly) {{ ambiguousCount = m.length; return null; }}
          return m[0].el;
        }}
      }}
      return undefined;
    }};
    const describe = (el) => ({{ el, name: norm(getAccName(el)), vis: isVisible(el) }});
    const candidates = allElements().filter(el => !isRootEl(el));
    const semantic = candidates.filter(el => inferRole(el) === wantRole).map(describe);
    // `snap` lists role-less clickable elements (cursor:pointer / tabindex) as [button];
    // they are searched after real controls of that role.
    // Built only when the real controls of that role gave nothing: it inspects the computed
    // style of every role-less element, which is costly on large pages.
    let implicitPool = null;
    const implicit = () => {{
      if (implicitPool === null) {{
        implicitPool = wantRole === 'button'
          ? candidates.filter(el => inferRole(el) === '' && isInteractive(el)).map(describe)
          : [];
      }}
      return implicitPool;
    }};

    let ambiguous = false;
    let hit;
    for (const pool of [() => semantic.filter(c => c.vis), () => implicit().filter(c => c.vis)]) {{
      hit = pickFrom(pool());
      if (hit === null) {{ ambiguous = true; break; }}
      if (hit) return hit;
    }}
    // The ref's own element (renamed since the snap) beats any hidden namesake.
    if (cssEl && !boundOnly) return cssEl;
    if (!ambiguous) {{
      for (const pool of [() => semantic.filter(c => !c.vis), () => implicit().filter(c => !c.vis)]) {{
        hit = pickFrom(pool());
        if (hit === null) break;
        if (hit) return hit;
      }}
    }}
    // Reported to the caller as "ambiguous", not "not found".
    if (ambiguous) window.__prAmbiguousTarget = ambiguousCount || 2;
    return null;
  }}

  if (cssEl) return cssEl;

  if (textQuery) {{
    const needle = textQuery.replace(/\s+/g, ' ').trim().toLowerCase();
    if (!needle) return null;
    const attrHit = (el) => {{
      for (const a of ['aria-label', 'placeholder', 'title', 'alt', 'value']) {{
        const v = el.getAttribute(a);
        if (v && v.toLowerCase().includes(needle)) return true;
      }}
      return false;
    }};
    const cands = [];
    for (const el of allElements()) {{
      if (isRootEl(el)) continue;
      const tag = el.tagName;
      if (tag === 'SCRIPT' || tag === 'STYLE' || tag === 'NOSCRIPT' || tag === 'TEMPLATE') continue;
      const labelled = tag === 'INPUT' || tag === 'SELECT' || tag === 'TEXTAREA' || el.hasAttribute('aria-labelledby');
      if (!labelled && !attrHit(el) && !(el.textContent || '').replace(/\s+/g, ' ').toLowerCase().includes(needle)) continue;
      const name = getAccName(el).toLowerCase();
      const full = (el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim().toLowerCase();
      if (!name.includes(needle) && !full.includes(needle)) continue;
      let depth = 0;
      for (let p = el.parentNode; p; p = p.parentNode || p.host) depth++;
      cands.push({{ el, name, full, depth, vis: isVisible(el), inter: isInteractive(el) }});
    }}
    const rank = (pool) => {{
      // 1. interactive control whose accessible name is exactly the query
      const t1 = pool.find(c => c.inter && c.name === needle);
      if (t1) return t1.el;
      // 2. deepest element whose text is exactly the query
      const exact = pool.filter(c => c.name === needle || c.full === needle);
      const leaf = exact.find(c => !exact.some(o => o !== c && c.el.contains(o.el)));
      if (leaf) return leaf.el;
      // 3. interactive control containing the query (tightest name wins)
      const t3 = pool.filter(c => c.inter && c.name.includes(needle))
        .sort((a, b) => a.name.length - b.name.length || b.depth - a.depth)[0];
      if (t3) return t3.el;
      // 4. smallest/deepest text container containing the query
      const t4 = pool.filter(c => !c.inter && c.full.length <= 200 && c.full.includes(needle))
        .sort((a, b) => a.full.length - b.full.length || b.depth - a.depth)[0];
      return t4 ? t4.el : null;
    }};
    const visibleHit = rank(cands.filter(c => c.vis));
    if (visibleHit) return visibleHit;
    // Hidden matches only when nothing visible matched, so NotVisible is still reported accurately.
    const hiddenHit = rank(cands.filter(c => !c.vis));
    if (hiddenHit) return hiddenHit;
  }}

  return null;
}}"#
        )
    });
    JS.as_str()
}

/// Compact ~175-byte `Runtime.callFunctionOn` stub invoking pre-installed
/// `globalThis.__prDomHelpers.checkActionability` on `this` in the `"playright"` isolated world.
pub const CHECK_ACTIONABILITY_STUB_FN_JS: &str = r#"async function(force, lenient, skipFrameWait) {
  const h = globalThis.__prDomHelpers;
  return (!h || h.v !== 1) ? "__PR_NEEDS_RUNTIME__" : await h.checkActionability.call(this, force, lenient, skipFrameWait);
}"#;

/// Idempotent `"playright"`-world installer for `globalThis.__prDomHelpers` (`extractInteractive`,
/// `resolveSelector`, `checkActionability`). Pre-installed once per isolated world so repeated
/// `snap` and actionability calls transmit compact ~155-byte stubs instead of 18-25 KB of JS.
pub fn dom_helpers_install_js() -> &'static str {
    static JS: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!(
            r#"(() => {{
  if (globalThis.__prDomHelpers && globalThis.__prDomHelpers.v === {DOM_HELPERS_VERSION}) return true;
  Object.defineProperty(globalThis, '__prDomHelpers', {{
    value: Object.freeze({{
      v: {DOM_HELPERS_VERSION},
      extractInteractive: {extract},
      resolveSelector: {resolve},
      checkActionability: {action},
    }}),
    configurable: true,
    enumerable: false,
    writable: false,
  }});
  return true;
}})()"#,
            extract = extract_interactive_fn_js(),
            resolve = resolve_selector_fn_js(),
            action = CHECK_ACTIONABILITY_FN_JS,
        )
    });
    JS.as_str()
}

/// Evaluates actionability (connected, scrolled into view, 2-frame stable, enabled, hit-test verified) on `this` element.
///
/// Frames are bounded by a 34ms timer so a throttled or frozen `requestAnimationFrame` can never
/// hang the probe. `force` skips the stability wait and the hit-test; `lenient` keeps the hit-test
/// but accepts an element that is still moving (ambient bobbing/pulsing animations).
pub const CHECK_ACTIONABILITY_FN_JS: &str = r#"async function(force, lenient, skipFrameWait) {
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

  const nextFrame = () => new Promise(resolve => {
    let done = false;
    const finish = () => { if (!done) { done = true; resolve(); } };
    const id = (window.__pr_native ? window.__pr_native.setTimeout : setTimeout)(finish, 34);
    if (typeof requestAnimationFrame === 'function') {
      ((window.__pr_native && window.__pr_native.requestAnimationFrame) || requestAnimationFrame)(() => { (window.__pr_native ? window.__pr_native.clearTimeout : clearTimeout)(id); finish(); });
    }
  });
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

  // `force` acts on the element as it is right now: no frame is awaited at all.
  // `skipFrameWait` is set when page scripts are disabled (in-page rAF/setTimeout won't fire).
  if (!force && !skipFrameWait) await nextFrame();
  const r1 = topRectOf(el);
  if (r1.width <= 0 || r1.height <= 0) return { status: 'not_visible' };
  const elWin = el.ownerDocument?.defaultView || window;
  const style = elWin.getComputedStyle(el);
  // Opacity does not count, as in Playwright: an `opacity: 0` checkbox drawn by its label is
  // still the control that takes the click.
  if (style.display === 'none' || style.visibility === 'hidden') {
    return { status: 'not_visible' };
  }

  let r2 = r1;
  if (!force && !skipFrameWait) {
    await nextFrame();
    r2 = topRectOf(el);
    // 1.0 CSS px tolerance: sub-pixel shimmer from fractional transforms / DPR rounding is not motion.
    if (!lenient && (
      Math.abs(r1.left - r2.left) > 1.0 ||
      Math.abs(r1.top - r2.top) > 1.0 ||
      Math.abs(r1.width - r2.width) > 1.0 ||
      Math.abs(r1.height - r2.height) > 1.0
    )) {
      return { status: 'not_stable' };
    }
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

/// Role inference shared by the extractor (which builds `@N` refs) and the resolver (which
/// finds them again), so the two cannot disagree about what a control is.
pub const ROLE_INFERENCE_JS: &str = r#"  const INTERACTIVE_ROLES = new Set([
    'button', 'link', 'textbox', 'searchbox', 'spinbutton', 'checkbox',
    'radio', 'combobox', 'menuitem', 'tab', 'switch', 'option'
  ]);
  // Explicit or native role of an element; '' when it has none.
  function semanticRole(el) {
    const explicit = (el.getAttribute('role') || '').trim().toLowerCase();
    if (explicit) return explicit;
    const tag = el.tagName;
    if (tag === 'A' && el.hasAttribute('href')) return 'link';
    if (tag === 'BUTTON' || tag === 'SUMMARY') return 'button';
    if (tag === 'SELECT') return 'combobox';
    if (tag === 'TEXTAREA') return 'textbox';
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
  // `el`'s own `::before` / `::after` text around `text`, as accessible names include it
  // (TodoMVC's "❯Mark all as complete"). Only quoted strings count; non-inline pseudo-elements
  // are set apart by spaces.
  function withPseudoText(el, text) {
    const part = (which) => {
      let st = null;
      try { st = ((el.ownerDocument && el.ownerDocument.defaultView) || window).getComputedStyle(el, which); } catch (_) {}
      if (!st || st.display === 'none' || st.visibility === 'hidden') return '';
      const c = st.content || '';
      // A single quoted string only: `"(" attr(x) ")"` and other multi-token values carry no
      // plain text here (the locator engine's CSS parser handles those).
      const m = c.match(/^(["'])((?:\\.|(?!\1)[^\\])*)\1$/);
      if (!m) return '';
      const t = m[2].replace(/\\(.)/g, '$1');
      return (st.display || 'inline') === 'inline' ? t : ` ${t} `;
    };
    return part('::before') + (text || '') + part('::after');
  }"#;

/// Page-side predicate `(el) => boolean`: does this field hold a credential (password,
/// one-time code, payment card data)? Single source of truth for everything that must never
/// read such a value off the page: capsules, the action recorder, hibernation drafts.
///
/// Signals, any of which is enough: `type=password`; a credential `autocomplete` token; CSS
/// text masking (`-webkit-text-security`); a field that was a password input earlier in the
/// page's life ("show password" toggles); a credential-looking `name` / `id`.
#[macro_export]
macro_rules! secret_field_fn_js {
    () => {
        r#"((el) => {
  // Remember every password input of the page (light DOM and open shadow roots), and any
  // that later stops being one ("show password" toggles), from the first time this predicate
  // runs in the document.
  // The sets of the window that OWNS the element: a same-origin frame tracks its own inputs
  // (its bootstrap hooks run in the frame), so the top window's sets know nothing about them.
  let win = window;
  try {
    const own = el && el.ownerDocument && el.ownerDocument.defaultView;
    if (own) win = own;
  } catch (_) {}
  const seen = (win.__prSecretSeen = win.__prSecretSeen || new WeakSet());
  const roots = (win.__prSecretRoots = win.__prSecretRoots || new WeakSet());
  const watchRoot = (root) => {
    if (!root) return;
    const isNew = !roots.has(root);
    if (isNew) {
      roots.add(root);
      try {
        new MutationObserver((records) => {
          for (const r of records) {
            if (r.type === 'attributes') {
              if ((r.oldValue || '').toLowerCase() === 'password') seen.add(r.target);
            } else {
              for (let i = 0; i < r.addedNodes.length; i++) {
                const n = r.addedNodes[i];
                if (n && n.nodeType === 1) sweepNode(n);
              }
            }
          }
        }).observe(root, {
          subtree: true, childList: true, attributes: true, attributeFilter: ['type'], attributeOldValue: true,
        });
      } catch (_) {}
      sweepNode(root);
    }
  };
  const sweepNode = (node) => {
    try {
      if (node.tagName === 'INPUT' && (node.getAttribute('type') || '').toLowerCase() === 'password') seen.add(node);
      if (node.shadowRoot) watchRoot(node.shadowRoot);
      if (node.querySelectorAll) {
        const pws = node.querySelectorAll('input[type="password" i]');
        for (let i = 0; i < pws.length; i++) seen.add(pws[i]);
      }
    } catch (_) {}
  };
  watchRoot((el && el.ownerDocument) || document);
  if (el && el.getRootNode) {
    for (let r = el.getRootNode(); r && r.nodeType === 11; r = r.host && r.host.getRootNode ? r.host.getRootNode() : null) {
      watchRoot(r);
    }
  }
  if (!el || el.nodeType !== 1 || !el.getAttribute) return false;
  // Walk up to the contenteditable editing host so children of a secret editable are classified the same.
  if (el.isContentEditable) {
    while (el.parentElement && el.parentElement.isContentEditable) el = el.parentElement;
  }
  // Only controls that take typed or chosen input can hold a secret.
  const tag = el.tagName;
  const attr = (n) => (el.getAttribute(n) || '').toLowerCase();
  const type = attr('type');
  if (tag === 'INPUT') {
    if (/^(checkbox|radio|button|submit|reset|file|image|range|color|hidden)$/.test(type)) return false;
  } else if (tag !== 'TEXTAREA' && tag !== 'SELECT' && !el.isContentEditable) {
    return false;
  }
  const mark = () => { try { seen.add(el); } catch (_) {} return true; };
  if (seen.has(el)) return true;
  if (type === 'password') return mark();
  if (/(^|\s)(current-password|new-password|one-time-code|cc-number|cc-csc|cc-exp(-month|-year)?)(\s|$)/.test(attr('autocomplete'))) return mark();
  try {
    const masked = getComputedStyle(el).webkitTextSecurity;
    if (masked && masked !== 'none') return mark();
  } catch (_) {}
  // name / id / aria-label / placeholder / associated label text, with camelCase split.
  const splitCamel = (s) => (s || '').replace(/([a-z0-9])([A-Z])/g, '$1-$2').toLowerCase();
  const namedRe = /(^|[^a-z])(password|passwd|passcode|passphrase|pwd|otp|totp|cvv|cvc|csc|pin|secret|token|apikey|ssn|credential|jwt|hmac)([^a-z]|$)|(^|[^a-z])(api[-_ ]?key|social[-_ ]?security|pin[-_ ]?code|(card|cc)[-_ ]?(number|num|no))([^a-z]|$)/;
  const bareCodeRe = /(^|[^a-z])code([^a-z]|$)/;
  const nonSecretCodeRe = /(^|[^a-z])(promo|coupon|discount|referral|postal|zip|country|area|currency|lang|language|locale)[-_ ]?code([^a-z]|$)/;
  const meta = [
    el.getAttribute('name'),
    el.getAttribute('id'),
    el.getAttribute('aria-label'),
    el.getAttribute('placeholder'),
  ];
  try {
    if (el.labels && el.labels.length) {
      for (const lbl of el.labels) {
        meta.push(lbl.textContent);
      }
    }
    const lb = el.getAttribute('aria-labelledby');
    if (lb) {
      const root = (el.getRootNode && el.getRootNode()) || el.ownerDocument || document;
      const doc = el.ownerDocument || document;
      for (const id of lb.trim().split(/\s+/)) {
        const ref = (root.getElementById && root.getElementById(id)) || (doc.getElementById && doc.getElementById(id));
        if (ref) meta.push(ref.textContent);
      }
    }
  } catch (_) {}
  let hasBareCode = false;
  let hasNonSecretCode = false;
  for (const raw of meta) {
    if (!raw) continue;
    const s = splitCamel(raw);
    if (namedRe.test(s)) return mark();
    if (bareCodeRe.test(s)) hasBareCode = true;
    if (nonSecretCodeRe.test(s)) hasNonSecretCode = true;
  }
  if (hasBareCode && !hasNonSecretCode) return mark();
  // Value-shape check: redact fields holding secret-prefixed keys or opaque tokens.
  const rawVal = (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT')
    ? (typeof el.value === 'string' ? el.value : '')
    : (el.isContentEditable ? (el.textContent || '') : '');
  if (rawVal) {
    const prefixRe = /^(?:sk_live_|sk_test_|rk_live_|rk_test_|pk_live_|pk_test_|whsec_|cs_live_|cs_test_|tok_|ghp_|gho_|ghu_|ghs_|ghr_|github_pat_|npm_|shpat_|shpca_|shppa_|shpss_|glpat-|xox[bpoars]-|pypi-)[A-Za-z0-9_-]{6,}$/;
    const awsRe = /^(?:AKIA|ASIA)[A-Z0-9]{16}$/;
    const uuidRe = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
    const cuidRe = /^c[a-z0-9]{24}$/;
    const ulidRe = /^[0-7][0-9A-HJKMNP-TV-Z]{25}$/i;
    const pubPrefixRe = /^(?:acct|acc|app|ast|ba|bld|card|cat|ch|chn|cmt|col|cus|cust|dep|doc|dpl|ent|env|evt|file|fld|img|in|inv|invoice|iss|item|itm|job|mem|member|msg|ntf|ord|order|org|pay|pi|plan|pm|price|prj|prod|proj|py|rec|rel|req|row|run|seti|src|sub|task|team|thr|tsk|tx|txn|user|usr|ver|ws)_[A-Za-z0-9]{8,36}$/;
    for (const piece of rawVal.trim().split(/\s+/)) {
      const tok = piece.replace(/^[.,:;'"()\[\]{}<>]+|[.,:;'"()\[\]{}<>]+$/g, '');
      if (!tok) continue;
      if (prefixRe.test(tok) || awsRe.test(tok)) return true;
      if (/^[a-z][a-z0-9+.-]*:\/\/[^/\s?#]+@[^/\s?#]+/i.test(tok)) return true;
      const unpad = tok.replace(/(?:=|%3[dD])+$/, '');
      if (unpad.length < 16) continue;
      if (!/^[A-Za-z0-9._~%+/-]+$/.test(unpad) || !/[A-Za-z]/.test(unpad)) continue;
      if (uuidRe.test(unpad)) continue;
      if (cuidRe.test(unpad) && /[0-9]/.test(unpad) && /[g-z]/.test(unpad)) continue;
      if (ulidRe.test(unpad) && /[0-9]/.test(unpad) && /[A-Za-z]/.test(unpad)) continue;
      if (pubPrefixRe.test(unpad) && /[0-9]/.test(unpad)) continue;
      if (/[0-9]/.test(unpad)) {
        // Avoid redacting simple word-slugs like `2024-01-15-release-notes`.
        const parts = unpad.split(/[-_]/);
        const looksSlug = parts.length >= 2 && parts.every((p) => p.length > 0 && p.length <= 20 && (/^[A-Za-z]{2,}$/.test(p) || /^\d{1,4}$/.test(p) || /^v\d+(?:\.\d+)*$/i.test(p)));
        if (!looksSlug) return true;
      } else {
        const hasUpper = /[A-Z]/.test(unpad);
        const hasLower = /[a-z]/.test(unpad);
        if (unpad.length < tok.length && hasUpper && hasLower) return true;
        if (unpad.length >= 20 && hasUpper && hasLower && !/[-_]/.test(unpad)) {
          const l2u = (unpad.match(/[a-z][A-Z]/g) || []).length;
          const upperRuns = (unpad.match(/[A-Z]{2,}/g) || []).length;
          if (l2u >= 4 || upperRuns >= 2 || /[+/]/.test(unpad)) return true;
        }
      }
    }
  }
  return false;
})"#
    };
}
pub const SECRET_FIELD_FN_JS: &str = secret_field_fn_js!();

/// `SECRET_FIELD_FN_JS` applied to the focused element, through open shadow roots and
/// same-origin frames. Used on engines without CDP `DOM.describeNode` pierce (WebKit):
/// any focused element that is not a native non-host control (`input`, `textarea`, `select`,
/// `button`, `dialog`, `a[href]`, `area[href]`, `summary`) — including `div[tabindex]`,
/// `contenteditable` hosts, custom elements, and `<body>` — fails closed.
pub fn focused_field_is_secret_js() -> String {
    format!(
        r#"(() => {{
  const isSecret = {SECRET_FIELD_FN_JS};
  let el = document.activeElement;
  let steps = 0;
  for (; steps < 12 && el; steps++) {{
    if (el.shadowRoot && el.shadowRoot.activeElement) {{ el = el.shadowRoot.activeElement; continue; }}
    if (el.tagName === 'IFRAME' || el.tagName === 'FRAME') {{
      let doc = null;
      try {{ doc = el.contentDocument; }} catch (_) {{}}
      if (!doc) return true;
      if (doc.activeElement) {{ el = doc.activeElement; continue; }}
    }}
    break;
  }}
  if (steps >= 12) return true;
  try {{ window.__prLastFocusedEl = el || null; }} catch (_) {{}}
  if (!el) return true;
  const doc = el.ownerDocument || document;
  let owner = window;
  try {{ owner = doc.defaultView || window; }} catch (_) {{}}
  if (owner.__prClosedShadowHosts && owner.__prClosedShadowHosts.has(el)) return true;
  if (!el.shadowRoot) {{
    const nativeNonHost = el.matches && el.matches('input,textarea,select,button,dialog,a[href],area[href],summary');
    if (!nativeNonHost) return true;
  }}
  return isSecret(el);
}})()"#
    )
}

/// Post-`key_press` companion to `focused_field_is_secret_js`: checks both the element that had
/// focus before the key (in case `keydown` mutated it into a secret field and moved focus away)
/// and the element that has focus after the key (in case the key moved focus into a secret field
/// or closed shadow host).
pub fn focused_field_is_secret_after_press_js() -> String {
    format!(
        r#"(() => {{
  const isSecret = {SECRET_FIELD_FN_JS};
  let prev = null;
  try {{ prev = window.__prLastFocusedEl || null; window.__prLastFocusedEl = null; }} catch (_) {{}}
  let el = document.activeElement;
  let steps = 0;
  for (; steps < 12 && el; steps++) {{
    if (el.shadowRoot && el.shadowRoot.activeElement) {{ el = el.shadowRoot.activeElement; continue; }}
    if (el.tagName === 'IFRAME' || el.tagName === 'FRAME') {{
      let doc = null;
      try {{ doc = el.contentDocument; }} catch (_) {{}}
      if (!doc) return true;
      if (doc.activeElement) {{ el = doc.activeElement; continue; }}
    }}
    break;
  }}
  if (steps >= 12) return true;
  if (prev && prev !== el) {{
    try {{ if (isSecret(prev)) return true; }} catch (_) {{ return true; }}
  }}
  if (!el) return true;
  const doc = el.ownerDocument || document;
  let owner = window;
  try {{ owner = doc.defaultView || window; }} catch (_) {{}}
  if (owner.__prClosedShadowHosts && owner.__prClosedShadowHosts.has(el)) return true;
  if (!el.shadowRoot) {{
    const nativeNonHost = el.matches && el.matches('input,textarea,select,button,dialog,a[href],area[href],summary');
    if (!nativeNonHost) return true;
  }}
  return isSecret(el);
}})()"#
    )
}

/// Chromium CDP companion: evaluates in the page and returns either a boolean verdict (`true` =
/// secret / cross-origin frame / closed host, `false` = definitely non-secret native control or
/// open-shadow element) OR the focused DOM element itself when it is a potential shadow host
/// (`div[tabindex]`, `contenteditable`, `<body>`, custom element, etc.) so CDP
/// `DOM.describeNode({ objectId, depth: 0, pierce: true })` can inspect whether it actually
/// hosts a closed shadow root (S-82-2 Option 1).
pub fn focused_field_probe_for_cdp_js(after_press: bool) -> String {
    let prev_check = if after_press {
        r#"  let prev = null;
  try { prev = window.__prLastFocusedEl || null; window.__prLastFocusedEl = null; } catch (_) {}
  if (prev && prev !== el) {
    try { if (isSecret(prev)) return true; } catch (_) { return true; }
  }"#
    } else {
        r#"  try { window.__prLastFocusedEl = el || null; } catch (_) {}"#
    };
    format!(
        r#"(() => {{
  const isSecret = {SECRET_FIELD_FN_JS};
  let el = document.activeElement;
  let steps = 0;
  for (; steps < 12 && el; steps++) {{
    if (el.shadowRoot && el.shadowRoot.activeElement) {{ el = el.shadowRoot.activeElement; continue; }}
    if (el.tagName === 'IFRAME' || el.tagName === 'FRAME') {{
      let doc = null;
      try {{ doc = el.contentDocument; }} catch (_) {{}}
      if (!doc) return true;
      if (doc.activeElement) {{ el = doc.activeElement; continue; }}
    }}
    break;
  }}
  if (steps >= 12) return true;
{prev_check}
  if (!el) return false;
  const doc = el.ownerDocument || document;
  let owner = window;
  try {{ owner = doc.defaultView || window; }} catch (_) {{}}
  if (owner.__prClosedShadowHosts && owner.__prClosedShadowHosts.has(el)) return true;
  if (isSecret(el)) return true;
  if (el.shadowRoot || (el.matches && el.matches('input,textarea,select,button,dialog,a[href],area[href],summary'))) {{
    return false;
  }}
  return el;
}})()"#
    )
}

pub const CAPTURE_PAGE_STATE_JS: &str = concat!(r#"(() => {
  const __prIsSecret = "#, secret_field_fn_js!(), r#";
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
    if (__prIsSecret(el)) return;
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
})()"#);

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

pub const CAPTURE_INDEXEDDB_JS: &str = r#"(async () => {
  const origin = window.location.origin;
  if (!origin || origin === 'null') return null;
  if (typeof indexedDB === 'undefined' || typeof indexedDB.databases !== 'function') {
    return { origin, indexedDB: [] };
  }

  const isPlainJson = (val, seen) => {
    if (val === null) return true;
    const t = typeof val;
    if (t === 'boolean' || t === 'string') return true;
    if (t === 'number') return Number.isFinite(val) && !Object.is(val, -0);
    if (t !== 'object') return false;
    if (seen.has(val)) return false;
    seen.add(val);
    let ok = false;
    if (Array.isArray(val)) {
      ok = val.every((item) => isPlainJson(item, seen));
    } else {
      const proto = Object.getPrototypeOf(val);
      if (proto === Object.prototype || proto === null) {
        ok = Object.keys(val).every((k) => isPlainJson(val[k], seen));
      }
    }
    seen.delete(val);
    return ok;
  };

  const bytesToBase64 = (bytes) => {
    let binary = '';
    const chunk = 0x8000;
    for (let i = 0; i < bytes.length; i += chunk) {
      binary += String.fromCharCode.apply(null, bytes.subarray(i, i + chunk));
    }
    return btoa(binary);
  };

  const typedArrayKind = (view) => {
    if (view instanceof Int8Array) return 'i8';
    if (view instanceof Uint8Array) return 'ui8';
    if (view instanceof Uint8ClampedArray) return 'ui8c';
    if (view instanceof Int16Array) return 'i16';
    if (view instanceof Uint16Array) return 'ui16';
    if (view instanceof Int32Array) return 'i32';
    if (view instanceof Uint32Array) return 'ui32';
    if (view instanceof Float32Array) return 'f32';
    if (view instanceof Float64Array) return 'f64';
    if (typeof BigInt64Array !== 'undefined' && view instanceof BigInt64Array) return 'bi64';
    if (typeof BigUint64Array !== 'undefined' && view instanceof BigUint64Array) return 'bui64';
    return 'ui8';
  };

  const encodeValue = (val, seen) => {
    if (val === undefined) return { v: 'undefined' };
    if (val === null) return { v: 'null' };
    const t = typeof val;
    if (t === 'boolean') return { b: val };
    if (t === 'string') return { s: val };
    if (t === 'number') {
      if (Number.isNaN(val)) return { v: 'NaN' };
      if (val === Infinity) return { v: 'Infinity' };
      if (val === -Infinity) return { v: '-Infinity' };
      if (Object.is(val, -0)) return { v: '-0' };
      return { n: val };
    }
    if (t === 'bigint') return { bi: val.toString() };
    if (val instanceof Date) return { d: Number.isNaN(val.getTime()) ? 'Invalid Date' : val.toISOString() };
    if (val instanceof RegExp) return { r: { p: val.source, f: val.flags } };
    if (typeof URL !== 'undefined' && val instanceof URL) return { u: val.href };
    if (ArrayBuffer.isView(val)) {
      const bytes = new Uint8Array(val.buffer, val.byteOffset, val.byteLength);
      return { ta: { b: bytesToBase64(bytes), k: typedArrayKind(val) } };
    }
    if (val instanceof ArrayBuffer) {
      return { ab: bytesToBase64(new Uint8Array(val)) };
    }
    if (seen.has(val)) return { v: 'undefined' };
    seen.add(val);
    let out;
    if (val instanceof Map) {
      out = { m: Array.from(val.entries()).map(([k, v]) => [encodeValue(k, seen), encodeValue(v, seen)]) };
    } else if (val instanceof Set) {
      out = { set: Array.from(val.values()).map((v) => encodeValue(v, seen)) };
    } else if (Array.isArray(val)) {
      out = { a: val.map((item) => encodeValue(item, seen)) };
    } else {
      out = { o: Object.keys(val).map((k) => ({ k, v: encodeValue(val[k], seen) })) };
    }
    seen.delete(val);
    return out;
  };

  const reqToPromise = (req) => new Promise((resolve, reject) => {
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error);
  });

  let infos = [];
  try {
    infos = await indexedDB.databases();
  } catch (_) {
    return { origin, indexedDB: [] };
  }

  const databases = [];
  for (const info of infos) {
    if (!info || !info.name) continue;
    let db;
    try {
      db = await new Promise((resolve, reject) => {
        const req = indexedDB.open(info.name);
        req.onsuccess = () => resolve(req.result);
        req.onerror = () => reject(req.error);
        req.onblocked = () => reject(new Error('blocked'));
      });
    } catch (_) {
      continue;
    }
    try {
      const storeNames = Array.from(db.objectStoreNames);
      const stores = [];
      for (const storeName of storeNames) {
        const tx = db.transaction([storeName], 'readonly');
        const store = tx.objectStore(storeName);
        const indexes = Array.from(store.indexNames).map((idxName) => {
          const idx = store.index(idxName);
          const idxOut = {
            name: idx.name,
            multiEntry: !!idx.multiEntry,
            unique: !!idx.unique,
          };
          if (typeof idx.keyPath === 'string') {
            idxOut.keyPath = idx.keyPath;
          } else if (Array.isArray(idx.keyPath)) {
            idxOut.keyPathArray = Array.from(idx.keyPath);
          }
          return idxOut;
        });
        const storeKeyPath = store.keyPath;
        const storeAutoIncrement = !!store.autoIncrement;
        const storeOutName = store.name;
        const hasInlineKey = storeKeyPath !== null;
        const [values, keys] = await Promise.all([
          reqToPromise(store.getAll()),
          reqToPromise(store.getAllKeys()),
        ]);
        const records = [];
        for (let i = 0; i < values.length; i++) {
          const rec = {};
          if (!hasInlineKey) {
            const k = keys[i];
            if (isPlainJson(k, new Set())) rec.key = k;
            else rec.keyEncoded = encodeValue(k, new Set());
          }
          const v = values[i];
          if (isPlainJson(v, new Set())) rec.value = v;
          else rec.valueEncoded = encodeValue(v, new Set());
          records.push(rec);
        }
        const storeOut = {
          name: storeOutName,
          autoIncrement: storeAutoIncrement,
          records,
          indexes,
        };
        if (typeof storeKeyPath === 'string') {
          storeOut.keyPath = storeKeyPath;
        } else if (Array.isArray(storeKeyPath)) {
          storeOut.keyPathArray = Array.from(storeKeyPath);
        }
        stores.push(storeOut);
      }
      databases.push({
        name: db.name,
        version: db.version,
        stores,
      });
    } catch (_) {
      // Skip database if it became unavailable mid-capture.
    } finally {
      try { db.close(); } catch (_) {}
    }
  }
  return { origin, indexedDB: databases };
})()"#;

const RESTORE_INDEXEDDB_FN_JS: &str = r#"async (expectedOrigin, databases) => {
  try {
    if (window.location.origin !== expectedOrigin) {
      return { ok: false, error: 'origin mismatch: ' + window.location.origin };
    }
    if (typeof indexedDB === 'undefined') {
      return { ok: false, error: 'indexedDB unavailable' };
    }

    const base64ToBytes = (b64) => {
      const bin = atob(b64);
      const out = new Uint8Array(bin.length);
      for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
      return out;
    };

    const decodeValue = (enc) => {
      if (!enc || typeof enc !== 'object') return enc;
      if (Object.prototype.hasOwnProperty.call(enc, 'v')) {
        switch (enc.v) {
          case 'undefined': return undefined;
          case 'null': return null;
          case 'NaN': return NaN;
          case 'Infinity': return Infinity;
          case '-Infinity': return -Infinity;
          case '-0': return -0;
          default: return undefined;
        }
      }
      if (Object.prototype.hasOwnProperty.call(enc, 'b')) return !!enc.b;
      if (Object.prototype.hasOwnProperty.call(enc, 'n')) return Number(enc.n);
      if (Object.prototype.hasOwnProperty.call(enc, 's')) return String(enc.s);
      if (Object.prototype.hasOwnProperty.call(enc, 'bi')) return BigInt(enc.bi);
      if (Object.prototype.hasOwnProperty.call(enc, 'd')) return new Date(enc.d);
      if (Object.prototype.hasOwnProperty.call(enc, 'u')) return new URL(enc.u);
      if (Object.prototype.hasOwnProperty.call(enc, 'r')) return new RegExp(enc.r.p, enc.r.f);
      if (Object.prototype.hasOwnProperty.call(enc, 'ab')) return base64ToBytes(enc.ab).buffer;
      if (Object.prototype.hasOwnProperty.call(enc, 'ta')) {
        const bytes = base64ToBytes(enc.ta.b);
        const buf = bytes.buffer;
        switch (enc.ta.k) {
          case 'i8': return new Int8Array(buf);
          case 'ui8': return bytes;
          case 'ui8c': return new Uint8ClampedArray(buf);
          case 'i16': return new Int16Array(buf);
          case 'ui16': return new Uint16Array(buf);
          case 'i32': return new Int32Array(buf);
          case 'ui32': return new Uint32Array(buf);
          case 'f32': return new Float32Array(buf);
          case 'f64': return new Float64Array(buf);
          case 'bi64': return new BigInt64Array(buf);
          case 'bui64': return new BigUint64Array(buf);
          default: return bytes;
        }
      }
      if (Object.prototype.hasOwnProperty.call(enc, 'm')) {
        return new Map(enc.m.map(([k, v]) => [decodeValue(k), decodeValue(v)]));
      }
      if (Object.prototype.hasOwnProperty.call(enc, 'set')) {
        return new Set(enc.set.map((v) => decodeValue(v)));
      }
      if (Object.prototype.hasOwnProperty.call(enc, 'a')) {
        return enc.a.map((item) => decodeValue(item));
      }
      if (Object.prototype.hasOwnProperty.call(enc, 'o')) {
        const obj = {};
        for (const entry of enc.o) {
          Object.defineProperty(obj, entry.k, {
            value: decodeValue(entry.v),
            enumerable: true,
            writable: true,
            configurable: true,
          });
        }
        return obj;
      }
      return enc;
    };

    let restored = 0;
    for (const dbSpec of databases) {
      if (!dbSpec || typeof dbSpec.name !== 'string' || !dbSpec.name) continue;
      const version = Number.isInteger(dbSpec.version) && dbSpec.version >= 1 ? dbSpec.version : 1;
      await new Promise((resolve) => {
        const delReq = indexedDB.deleteDatabase(dbSpec.name);
        delReq.onsuccess = () => resolve();
        delReq.onerror = () => resolve();
        delReq.onblocked = () => resolve();
      });

      const db = await new Promise((resolve, reject) => {
        const openReq = indexedDB.open(dbSpec.name, version);
        openReq.onupgradeneeded = () => {
          const upgradeDb = openReq.result;
          for (const storeSpec of dbSpec.stores || []) {
            if (!storeSpec || typeof storeSpec.name !== 'string') continue;
            const opts = { autoIncrement: !!storeSpec.autoIncrement };
            if (typeof storeSpec.keyPath === 'string') {
              opts.keyPath = storeSpec.keyPath;
            } else if (Array.isArray(storeSpec.keyPathArray)) {
              opts.keyPath = storeSpec.keyPathArray;
            }
            const store = upgradeDb.createObjectStore(storeSpec.name, opts);
            for (const idxSpec of storeSpec.indexes || []) {
              if (!idxSpec || typeof idxSpec.name !== 'string') continue;
              const idxKeyPath = typeof idxSpec.keyPath === 'string'
                ? idxSpec.keyPath
                : Array.isArray(idxSpec.keyPathArray)
                  ? idxSpec.keyPathArray
                  : '';
              store.createIndex(idxSpec.name, idxKeyPath, {
                multiEntry: !!idxSpec.multiEntry,
                unique: !!idxSpec.unique,
              });
            }
          }
        };
        openReq.onsuccess = () => resolve(openReq.result);
        openReq.onerror = () => reject(openReq.error || new Error('open failed'));
        openReq.onblocked = () => reject(new Error('open blocked'));
      });

      try {
        const storesWithRecords = (dbSpec.stores || []).filter(
          (s) => s && typeof s.name === 'string' && Array.isArray(s.records) && s.records.length > 0
        );
        if (storesWithRecords.length > 0) {
          const tx = db.transaction(storesWithRecords.map((s) => s.name), 'readwrite');
          const txDone = new Promise((resolve, reject) => {
            tx.oncomplete = () => resolve();
            tx.onerror = () => reject(tx.error || new Error('transaction failed'));
            tx.onabort = () => reject(tx.error || new Error('transaction aborted'));
          });
          for (const storeSpec of storesWithRecords) {
            const store = tx.objectStore(storeSpec.name);
            const hasInlineKey = store.keyPath !== null;
            for (const rec of storeSpec.records) {
              const val = Object.prototype.hasOwnProperty.call(rec, 'valueEncoded')
                ? decodeValue(rec.valueEncoded)
                : rec.value;
              if (hasInlineKey) {
                store.put(val);
              } else if (Object.prototype.hasOwnProperty.call(rec, 'keyEncoded')) {
                store.put(val, decodeValue(rec.keyEncoded));
              } else if (Object.prototype.hasOwnProperty.call(rec, 'key')) {
                store.put(val, rec.key);
              } else {
                store.put(val);
              }
            }
          }
          await txDone;
        }
        restored++;
      } finally {
        try { db.close(); } catch (_) {}
      }
    }
    return { ok: true, restored };
  } catch (err) {
    return { ok: false, error: String(err && err.message ? err.message : err) };
  }
}"#;

pub fn build_restore_indexeddb_js(
    expected_origin: &str,
    databases: &[playright_protocol::IndexedDbDatabaseSpec],
) -> String {
    let origin_json = serde_json::to_string(expected_origin).unwrap_or_else(|_| "\"\"".to_string());
    let dbs_json = serde_json::to_string(databases).unwrap_or_else(|_| "[]".to_string());
    format!("({RESTORE_INDEXEDDB_FN_JS})({origin_json}, {dbs_json})")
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn deep_query_branch_probes_all_matching_shadow_hosts() {
        let resolve_js = build_resolve_selector_js(Some("x-card button.save"), None, None);
        // Minimal DOM shim with two <x-card> shadow hosts where only the 2nd contains button.save.
        let harness = format!(
            r#"
const NodeFilter = {{ SHOW_ELEMENT: 1 }};
function makeNode(tag, classes, id) {{
  const node = {{
    nodeType: 1,
    tagName: tag.toUpperCase(),
    classes: new Set(classes || []),
    id: id || '',
    children: [],
    shadowRoot: null,
    ownerDocument: null,
    matches(sel) {{
      const s = sel.trim();
      if (s === 'x-card') return this.tagName === 'X-CARD';
      if (s === 'button.save') return this.tagName === 'BUTTON' && this.classes.has('save');
      return false;
    }},
    querySelectorAll(sel) {{
      const out = [];
      const walk = (n) => {{
        for (const c of n.children) {{
          if (c.matches(sel)) out.push(c);
          walk(c);
        }}
      }};
      walk(this);
      return out;
    }},
    querySelector(sel) {{
      return this.querySelectorAll(sel)[0] || null;
    }},
  }};
  return node;
}}
function makeShadowRoot(doc) {{
  return {{
    nodeType: 11,
    children: [],
    ownerDocument: doc,
    querySelectorAll(sel) {{
      const out = [];
      const walk = (n) => {{
        for (const c of n.children) {{
          if (c.matches(sel)) out.push(c);
          walk(c);
        }}
      }};
      walk(this);
      return out;
    }},
    querySelector(sel) {{
      return this.querySelectorAll(sel)[0] || null;
    }},
  }};
}}
const html = makeNode('html');
const body = makeNode('body');
html.children.push(body);
const card1 = makeNode('x-card', [], 'card1');
const card2 = makeNode('x-card', [], 'card2');
body.children.push(card1, card2);

const document = {{
  documentElement: html,
  body,
  querySelectorAll: (sel) => html.querySelectorAll(sel),
  querySelector: (sel) => html.querySelector(sel),
  createTreeWalker(root) {{
    const list = [];
    const visit = (n) => {{
      list.push(n);
      for (const c of n.children || []) visit(c);
    }};
    visit(root);
    let idx = 0;
    return {{
      get currentNode() {{ return list[idx] || null; }},
      nextNode() {{ idx += 1; return list[idx] || null; }},
    }};
  }},
}};
html.ownerDocument = document;
body.ownerDocument = document;
card1.ownerDocument = document;
card2.ownerDocument = document;

card1.shadowRoot = makeShadowRoot(document);
const cancelBtn = makeNode('button', ['cancel'], 'cancel-btn');
cancelBtn.ownerDocument = document;
card1.shadowRoot.children.push(cancelBtn);

card2.shadowRoot = makeShadowRoot(document);
const saveBtn = makeNode('button', ['save'], 'save-btn');
saveBtn.ownerDocument = document;
card2.shadowRoot.children.push(saveBtn);

globalThis.NodeFilter = NodeFilter;
globalThis.document = document;
globalThis.window = globalThis;

const resolved = {resolve_js};
if (!resolved || resolved.id !== 'save-btn') {{
  console.error('Expected save-btn, got:', resolved && resolved.id);
  process.exit(1);
}}
console.log(resolved.id);
"#
        );

        let output = Command::new("node")
            .arg("-e")
            .arg(&harness)
            .output()
            .expect("node must be available to run dom_js regression test");
        assert!(
            output.status.success(),
            "node harness failed: stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "save-btn");
    }

    #[test]
    fn stable_css_selector_and_anchor_classify_identity_vs_positional() {
        for stable in [
            "#submit",
            r#"[data-testid="save"]"#,
            r#"[data-testid="save btn"]"#,
            r#"[data-test="ok"]"#,
            r#"[data-cy="row-2"]"#,
            r#"[data-qa="cta"]"#,
            r#"[data-row-id="42"] button"#,
            r#"[data-item-id="x"] > a"#,
            r#"input[name="email"]"#,
            r#"input[name="plan"][value="pro"]"#,
            r#"select[name="country"]"#,
            r#"textarea[name="bio"]"#,
            r#"button[name="save"]"#,
            r#"form[name="billing"] input[type="email"]"#,
            r#"a[href="/items/42"]"#,
            "#row-2 button",
            "#row-2 > button",
            "#card2 #save",
        ] {
            assert!(is_stable_css_selector(stable), "expected stable: {stable}");
            assert!(stable_css_anchor(stable).is_some(), "expected anchor: {stable}");
        }

        // Anchored positional paths: NOT stable as full CSS, but HAVE a stable leading anchor.
        for (sel, expected_anchor) in [
            ("#row-2 > button:nth-of-type(2)", "#row-2"),
            (r#"[data-testid="row-2"] > td:nth-of-type(2) > button"#, r#"[data-testid="row-2"]"#),
            (r#"[data-row-id="7"] > div:first-child > button"#, r#"[data-row-id="7"]"#),
            (r#"form[name="checkout"] > button:nth-child(3)"#, r#"form[name="checkout"]"#),
        ] {
            assert!(!is_stable_css_selector(sel), "positional path must not be stable CSS: {sel}");
            assert_eq!(stable_css_anchor(sel), Some(expected_anchor), "{sel}");
        }

        // Purely positional or unanchored selectors: neither stable nor anchored.
        for positional in [
            "",
            "body > div:nth-of-type(2) > button",
            "div > button",
            "button",
            "#a, #b",
            "#foo:nth-child(2)",
            r#"[class="btn"]"#,
        ] {
            assert!(!is_stable_css_selector(positional), "must not be stable: {positional}");
            assert!(stable_css_anchor(positional).is_none(), "must have no anchor: {positional}");
        }
    }

    #[test]
    fn rebound_role_for_lost_node_enforces_bound_modes() {
        // Unique named ref -> upgrades to [bound].
        assert_eq!(
            rebound_role_for_lost_node(Some(("button", "Beta")), Some("body > button:nth-of-type(2)"), None),
            Some(Some(("button[bound]".into(), "Beta".into())))
        );
        // [rebind-css] with stable CSS -> upgrades to [bound-css].
        assert_eq!(
            rebound_role_for_lost_node(Some(("textbox[rebind-css]", "")), Some(r#"input[name="email"]"#), None),
            Some(Some(("textbox[bound-css]".into(), String::new())))
        );
        // [rebind-css] with positional CSS -> fails closed (None).
        assert_eq!(
            rebound_role_for_lost_node(Some(("button[rebind-css]", "Delete")), Some("body > div:nth-of-type(2) > button"), None),
            None
        );
        // [rebind-anchor] with stable anchor + name -> upgrades to [bound-anchor].
        assert_eq!(
            rebound_role_for_lost_node(Some(("button[rebind-anchor]", "Delete")), Some("#row-2 > button:nth-of-type(2)"), None),
            Some(Some(("button[bound-anchor]".into(), "Delete".into())))
        );
        // Unnamed without role: only allowed if stable CSS.
        assert_eq!(
            rebound_role_for_lost_node(None, Some("#icon-btn"), None),
            Some(None)
        );
        assert_eq!(
            rebound_role_for_lost_node(None, Some("body > div:nth-of-type(3) > button"), None),
            None
        );
    }

    #[test]
    fn build_restore_indexeddb_js_embeds_origin_and_databases() {
        let dbs = vec![playright_protocol::IndexedDbDatabaseSpec {
            name: "firebaseLocalStorageDb".to_string(),
            version: 2,
            stores: vec![playright_protocol::IndexedDbStoreSpec {
                name: "firebaseLocalStorage".to_string(),
                auto_increment: false,
                key_path: Some("fbase_key".to_string()),
                key_path_array: None,
                records: vec![playright_protocol::IndexedDbRecordSpec {
                    key: None,
                    key_encoded: None,
                    value: Some(serde_json::json!({ "fbase_key": "k1", "token": "t1" })),
                    value_encoded: None,
                }],
                indexes: vec![],
            }],
        }];
        let js = build_restore_indexeddb_js("https://app.example.com", &dbs);
        assert!(js.contains("\"https://app.example.com\""));
        assert!(js.contains("firebaseLocalStorageDb"));
        assert!(js.contains("\"keyPath\":\"fbase_key\""));
    }

    #[test]
    fn playright_world_bootstrap_scans_declarative_and_open_shadow_roots_on_non_leaf_mutations() {
        use std::process::Command;

        let harness = format!(
            r#"
const observers = [];
class FakeMutationObserver {{
  constructor(cb) {{ this.cb = cb; this.target = null; observers.push(this); }}
  observe(target) {{ this.target = target; }}
  disconnect() {{}}
}}
const makeEl = (tag, attrs = {{}}, children = [], shadowRoot = null) => {{
  const el = {{
    nodeType: 1,
    tagName: tag.toUpperCase(),
    attrs: Object.assign({{}}, attrs),
    children,
    shadowRoot,
    get firstElementChild() {{ return this.children.find(c => c.nodeType === 1) || null; }},
    getAttribute(k) {{ return this.attrs[k] ?? null; }},
    querySelectorAll(sel) {{
      const out = [];
      const walk = (n) => {{
        for (const c of (n.children || [])) {{
          if (c.nodeType === 1 && c.tagName === 'INPUT' && (c.getAttribute('type') || '').toLowerCase() === 'password') {{
            out.push(c);
          }}
          walk(c);
        }}
      }};
      walk(this);
      return out;
    }},
  }};
  return el;
}};

let walkerCalls = 0;
const html = makeEl('html', {{}}, []);
globalThis.MutationObserver = FakeMutationObserver;
globalThis.performance = {{ now: () => 100 }};
globalThis.window = globalThis;
globalThis.addEventListener = () => {{}};
globalThis.document = {{
  nodeType: 9,
  documentElement: html,
  children: [html],
  addEventListener() {{}},
  querySelectorAll(sel) {{ return html.querySelectorAll(sel); }},
  createTreeWalker(root) {{
    walkerCalls++;
    const flat = [];
    const collect = (n) => {{
      for (const c of (n.children || [])) {{
        if (c.nodeType === 1) flat.push(c);
        collect(c);
      }}
    }};
    collect(root);
    let idx = 0;
    return {{ nextNode() {{ return idx < flat.length ? flat[idx++] : null; }} }};
  }},
}};

{bootstrap}

const walkerAfterInit = walkerCalls;
const docSecretObserver = observers.find(o => o.target === globalThis.document);
if (!docSecretObserver) {{
  console.error('Missing document secret observer');
  process.exit(1);
}}

// 1. Leaf element without children must NOT invoke TreeWalker.
const leafDiv = makeEl('div', {{}}, []);
docSecretObserver.cb([{{ type: 'childList', addedNodes: [leafDiv] }}]);
if (walkerCalls !== walkerAfterInit) {{
  console.error('Leaf mutation unexpectedly ran TreeWalker:', walkerCalls, walkerAfterInit);
  process.exit(1);
}}

// 2. Non-leaf wrapper containing a nested declarative/open shadow host with <input type="password">
// MUST be scanned so both shadowRoot and password input are tracked.
const pwInput = makeEl('input', {{ type: 'password' }});
const nestedShadow = {{
  nodeType: 11,
  children: [pwInput],
  querySelectorAll() {{ return [pwInput]; }},
}};
const shadowHost = makeEl('my-login-box', {{}}, [], nestedShadow);
const wrapper = makeEl('div', {{}}, [shadowHost]);
docSecretObserver.cb([{{ type: 'childList', addedNodes: [wrapper] }}]);

if (!window.__prSecretRoots.has(nestedShadow)) {{
  console.error('Nested declarative/open shadowRoot was not registered in __prSecretRoots');
  process.exit(1);
}}
if (!window.__prSecretSeen.has(pwInput)) {{
  console.error('Password input inside nested shadowRoot was not registered in __prSecretSeen');
  process.exit(1);
}}
console.log('ok');
"#,
            bootstrap = PLAYRIGHT_WORLD_BOOTSTRAP_JS,
        );

        let output = Command::new("node")
            .arg("-e")
            .arg(&harness)
            .output()
            .expect("node must be available to run dom_js bootstrap test");
        assert!(
            output.status.success(),
            "node harness failed: stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "ok");
    }

    #[test]
    fn dom_helper_stubs_are_compact_and_install_cleanly() {
        let extract_full = build_extract_interactive_js(false, 80);
        let extract_stub = build_extract_interactive_stub_js(false, 80, false);
        assert!(extract_full.len() > 12_000, "full extract JS expected >12KB");
        assert!(extract_stub.len() < 260, "extract stub should be <260B, got {}", extract_stub.len());
        assert!(extract_stub.contains(crate::locator_js::LOCATOR_RUNTIME_SENTINEL));

        let resolve_full = build_resolve_selector_js(Some("#btn"), Some(("button", "Save")), None);
        let resolve_stub = build_resolve_selector_stub_js(Some("#btn"), Some(("button", "Save")), None);
        assert!(resolve_full.len() > 12_000, "full resolve JS expected >12KB");
        assert!(resolve_stub.len() < 280, "resolve stub should be <280B, got {}", resolve_stub.len());
        assert!(resolve_stub.contains(crate::locator_js::LOCATOR_RUNTIME_SENTINEL));

        assert!(CHECK_ACTIONABILITY_FN_JS.len() > 4_000);
        assert!(CHECK_ACTIONABILITY_STUB_FN_JS.len() < 240);
        assert!(CHECK_ACTIONABILITY_STUB_FN_JS.contains(crate::locator_js::LOCATOR_RUNTIME_SENTINEL));

        let install = dom_helpers_install_js();
        assert!(install.contains("globalThis.__prDomHelpers"));
        assert!(install.contains("extractInteractive"));
        assert!(install.contains("resolveSelector"));
        assert!(install.contains("checkActionability"));

        // Verify in Node that stub returns sentinel before install and executes after install.
        let harness = format!(
            r#"
globalThis.window = globalThis;
const before = {resolve_stub};
if (before !== {sentinel}) {{
  console.error('Expected sentinel before install, got:', before);
  process.exit(1);
}}
const installed = {install};
if (installed !== true || !globalThis.__prDomHelpers || globalThis.__prDomHelpers.v !== {ver}) {{
  console.error('Install failed');
  process.exit(1);
}}
// Idempotent second install
if ({install} !== true) process.exit(1);
console.log('ok');
"#,
            sentinel = serde_json::to_string(crate::locator_js::LOCATOR_RUNTIME_SENTINEL).unwrap(),
            ver = DOM_HELPERS_VERSION,
        );
        let output = Command::new("node")
            .arg("-e")
            .arg(&harness)
            .output()
            .expect("node must be available to test dom_helpers_install_js");
        assert!(
            output.status.success(),
            "node harness failed: stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "ok");
    }
}
