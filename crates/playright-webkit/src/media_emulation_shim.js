// Media feature emulation for WebKit (`prefers-reduced-motion`, `forced-colors`,
// `prefers-contrast`), injected as a document-start user script in the page world and re-run
// whenever `page.emulateMedia()` updates those dimensions.
// `media` (`screen`/`print`) is handled natively via `WKWebView.mediaType`, and `colorScheme`
// (`light`/`dark`) is handled natively via `NSAppearance`.
// Placeholders are replaced by JSON strings or `null` (null = restore system default).
// Idempotent: a second run only updates the active overrides and re-syncs styles/matchMedia.
(() => {
  'use strict';
  const G = globalThis;
  const REG = Symbol.for('playright.mediaEmulation');
  const cfgReducedMotion = __PR_REDUCED_MOTION__;
  const cfgForcedColors = __PR_FORCED_COLORS__;
  const cfgContrast = __PR_CONTRAST__;
  const prior = G[REG];
  if (prior) {
    prior.set(cfgReducedMotion, cfgForcedColors, cfgContrast);
    return;
  }

  const S = { reducedMotion: null, forcedColors: null, contrast: null };
  const def = (obj, name, value) =>
    Object.defineProperty(obj, name, { value, writable: true, configurable: true, enumerable: false });
  const named = (name, fn) => def(fn, 'name', name);

  const TRUE_EXPR = '(min-width: 0px)';
  const FALSE_EXPR = '(max-width: 0px)';
  const HAS_FEATURE_RE = /\(\s*(?:prefers-reduced-motion|forced-colors|prefers-contrast)(?:\s*:\s*[a-z-]+)?\s*\)/i;
  const FEATURE_RE = /\(\s*(prefers-reduced-motion|forced-colors|prefers-contrast)(?:\s*:\s*([a-z-]+))?\s*\)/gi;

  const evalFeature = (name, val) => {
    const k = name.toLowerCase();
    const emulated = k === 'prefers-reduced-motion' ? S.reducedMotion
      : k === 'forced-colors' ? S.forcedColors
      : k === 'prefers-contrast' ? S.contrast
      : null;
    if (emulated === null) return null;
    if (!val) {
      if (k === 'prefers-reduced-motion') return emulated === 'reduce';
      if (k === 'forced-colors') return emulated === 'active';
      if (k === 'prefers-contrast') return emulated !== 'no-preference';
      return false;
    }
    return emulated === val.toLowerCase();
  };

  const rewriteQuery = (q) => {
    if (!q || (S.reducedMotion === null && S.forcedColors === null && S.contrast === null)) return q;
    return String(q).replace(FEATURE_RE, (full, name, val) => {
      const res = evalFeature(name, val);
      if (res === null) return full;
      return res ? TRUE_EXPR : FALSE_EXPR;
    });
  };

  // ---- CSSOM @media rule rewriting -----------------------------------------------------
  const origMediaText = new WeakMap();
  const observedLinks = new WeakSet();

  const syncRuleList = (rules) => {
    if (!rules) return;
    for (let i = 0; i < rules.length; i++) {
      const r = rules[i];
      if (r && r.media && typeof r.media.mediaText === 'string') {
        let orig = origMediaText.get(r);
        if (orig === undefined) {
          orig = r.media.mediaText;
          if (!HAS_FEATURE_RE.test(orig)) {
            if (r.cssRules) syncRuleList(r.cssRules);
            continue;
          }
          origMediaText.set(r, orig);
        }
        const next = rewriteQuery(orig);
        if (r.media.mediaText !== next) {
          try { r.media.mediaText = next; } catch (_) {}
        }
      }
      if (r && r.cssRules) syncRuleList(r.cssRules);
    }
  };

  const syncSheet = (sheet) => {
    if (!sheet) return;
    try {
      if (sheet.cssRules) syncRuleList(sheet.cssRules);
    } catch (_) { /* cross-origin stylesheet */ }
  };

  const syncRoot = (root) => {
    if (!root) return;
    try {
      if (root.styleSheets) {
        for (let i = 0; i < root.styleSheets.length; i++) syncSheet(root.styleSheets[i]);
      }
      if (root.adoptedStyleSheets) {
        for (let i = 0; i < root.adoptedStyleSheets.length; i++) syncSheet(root.adoptedStyleSheets[i]);
      }
    } catch (_) {}
  };

  const syncAllStylesheets = () => {
    if (typeof G.document === 'undefined' || !G.document) return;
    syncRoot(G.document);
    try {
      const all = G.document.querySelectorAll ? G.document.querySelectorAll('*') : [];
      for (let i = 0; i < all.length; i++) {
        const el = all[i];
        if (el.tagName === 'LINK' && !observedLinks.has(el)) {
          observedLinks.add(el);
          el.addEventListener('load', syncAllStylesheets, { passive: true });
        }
        if (el.shadowRoot) syncRoot(el.shadowRoot);
      }
    } catch (_) {}
  };

  // ---- window.matchMedia wrapper -------------------------------------------------------
  const trackedMqls = [];
  if (typeof G.matchMedia === 'function') {
    const nativeMatchMedia = G.matchMedia.bind(G);
    def(G, 'matchMedia', named('matchMedia', function matchMedia(query) {
      const qStr = String(query);
      if (!HAS_FEATURE_RE.test(qStr)) return nativeMatchMedia(qStr);
      const origMedia = nativeMatchMedia(qStr).media;
      const listeners = new Set();
      let onchangeFn = null;
      const getMatches = () => nativeMatchMedia(rewriteQuery(qStr)).matches;
      const state = { lastMatches: getMatches() };
      const mql = {
        get media() { return origMedia; },
        get matches() { return getMatches(); },
        get onchange() { return onchangeFn; },
        set onchange(fn) { onchangeFn = typeof fn === 'function' ? fn : null; },
        addEventListener(type, fn) { if (type === 'change' && typeof fn === 'function') listeners.add(fn); },
        removeEventListener(type, fn) { if (type === 'change') listeners.delete(fn); },
        addListener(fn) { if (typeof fn === 'function') listeners.add(fn); },
        removeListener(fn) { listeners.delete(fn); },
        dispatchEvent(ev) {
          if (ev && ev.type === 'change') {
            if (typeof onchangeFn === 'function') {
              try { onchangeFn.call(mql, ev); } catch (_) {}
            }
            for (const fn of Array.from(listeners)) {
              try { fn.call(mql, ev); } catch (_) {}
            }
          }
          return true;
        },
      };
      if (typeof WeakRef === 'function') {
        trackedMqls.push({ ref: new WeakRef(mql), state, getMatches });
      }
      return mql;
    }));
  }

  const notifyTrackedMqls = () => {
    for (let i = trackedMqls.length - 1; i >= 0; i--) {
      const entry = trackedMqls[i];
      const mql = entry.ref.deref();
      if (!mql) {
        trackedMqls.splice(i, 1);
        continue;
      }
      const next = entry.getMatches();
      if (next !== entry.state.lastMatches) {
        entry.state.lastMatches = next;
        let ev;
        try {
          ev = typeof MediaQueryListEvent === 'function'
            ? new MediaQueryListEvent('change', { media: mql.media, matches: next })
            : { type: 'change', media: mql.media, matches: next };
        } catch (_) {
          ev = { type: 'change', media: mql.media, matches: next };
        }
        mql.dispatchEvent(ev);
      }
    }
  };

  // Watch for stylesheets added after document-start.
  if (typeof G.document !== 'undefined' && G.document) {
    const startObserver = () => {
      syncAllStylesheets();
      const target = G.document.documentElement || G.document;
      if (!target || typeof MutationObserver !== 'function') return;
      try {
        new MutationObserver((records) => {
          let needsSync = false;
          for (const rec of records) {
            if (rec.type === 'childList') {
              for (const n of rec.addedNodes) {
                if (n && n.nodeType === 1 && (n.tagName === 'STYLE' || n.tagName === 'LINK' || (n.querySelector && n.querySelector('style,link')))) {
                  needsSync = true;
                  break;
                }
              }
            } else if (rec.target && rec.target.parentNode && rec.target.parentNode.tagName === 'STYLE') {
              needsSync = true;
            }
            if (needsSync) break;
          }
          if (needsSync) syncAllStylesheets();
        }).observe(target, { childList: true, subtree: true, characterData: true });
      } catch (_) {}
    };
    if (G.document.readyState === 'loading') {
      G.document.addEventListener('DOMContentLoaded', startObserver, { once: true });
      G.addEventListener('load', syncAllStylesheets, { once: true });
    } else {
      startObserver();
    }
  }

  def(G, REG, {
    set(reducedMotion, forcedColors, contrast) {
      S.reducedMotion = reducedMotion === null || reducedMotion === undefined ? null : String(reducedMotion);
      S.forcedColors = forcedColors === null || forcedColors === undefined ? null : String(forcedColors);
      S.contrast = contrast === null || contrast === undefined ? null : String(contrast);
      syncAllStylesheets();
      notifyTrackedMqls();
    },
  });
  G[REG].set(cfgReducedMotion, cfgForcedColors, cfgContrast);
})();
