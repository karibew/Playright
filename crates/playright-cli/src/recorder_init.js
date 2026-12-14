(() => {
  if (window.__prRecInstalled) return;
  window.__prRecInstalled = true;
  const KEY = '__pr_rec_events';
  let memQueue = [];
  const load = () => {
    try { return JSON.parse(sessionStorage.getItem(KEY) || '[]'); } catch { return memQueue.slice(); }
  };
  const save = (arr) => {
    memQueue = arr.slice();
    try { sessionStorage.setItem(KEY, JSON.stringify(arr)); } catch {}
  };
  const pushEv = (ev) => {
    const arr = load();
    if (
      ev.kind === 'fill' &&
      arr.length > 0 &&
      arr[arr.length - 1].kind === 'fill' &&
      arr[arr.length - 1].locator === ev.locator &&
      arr[arr.length - 1].url === ev.url
    ) {
      const last = arr[arr.length - 1];
      // Once a field was seen as a credential, it stays one for the whole recording.
      last.secret = !!(last.secret || ev.secret);
      last.value = last.secret ? '' : ev.value;
    } else {
      arr.push(ev);
    }
    save(arr);
  };
  window.__prDrainRecEvents = () => {
    const arr = load();
    memQueue = [];
    try { sessionStorage.removeItem(KEY); } catch {}
    return arr;
  };
  const lastFilledByEl = new WeakMap();
  // Shared with the daemon: credentials are never read off the page.
  const isSecretField = __PR_SECRET_FIELD_FN__;
  // Run once now: starts tracking password inputs before the user touches anything.
  isSecretField(null);
  const esc = (s) => JSON.stringify(String(s || ''));
  const norm = (s) => String(s || '').replace(/\s+/g, ' ').trim();
  const isStableCssId = (id) => {
    if (!id || !/^[A-Za-z][A-Za-z0-9_-]{0,63}$/.test(id)) return false;
    if (/^(radix-|headlessui-|react-select-|mui-|ember\d|v-\d)/i.test(id)) return false;
    return true;
  };
  const allOpenElements = (root = document, out = []) => {
    const base = root === document ? document.documentElement : root;
    if (!base || !base.querySelectorAll) return out;
    if (base.nodeType === 1) out.push(base);
    base.querySelectorAll('*').forEach((n) => {
      out.push(n);
      if (n.shadowRoot) allOpenElements(n.shadowRoot, out);
    });
    return out;
  };
  const inferNativeRole = (el) => {
    const explicit = (el.getAttribute('role') || '').trim();
    if (explicit) return explicit;
    const tag = el.tagName.toLowerCase();
    if (tag === 'button') return 'button';
    if (tag === 'a' && el.hasAttribute('href')) return 'link';
    if (tag === 'textarea') return 'textbox';
    if (tag === 'select') return 'combobox';
    if (tag === 'input') {
      const t = (el.getAttribute('type') || 'text').toLowerCase();
      if (t === 'button' || t === 'submit' || t === 'reset') return 'button';
      if (t === 'checkbox') return 'checkbox';
      if (t === 'radio') return 'radio';
      if (t === 'search') return 'searchbox';
      if (t === 'number') return 'spinbutton';
      if (t !== 'hidden' && t !== 'file' && t !== 'range' && t !== 'color' && t !== 'image') return 'textbox';
    }
    return '';
  };
  const getLabelText = (el) => {
    const rootNode = el.getRootNode ? el.getRootNode() : document;
    const byId = (id) => (rootNode && rootNode.getElementById ? rootNode.getElementById(id) : null) || document.getElementById(id);
    const labelledBy = el.getAttribute('aria-labelledby');
    if (labelledBy) {
      const txt = norm(labelledBy.split(/\s+/).map((id) => byId(id)?.innerText || '').filter(Boolean).join(' '));
      if (txt) return txt;
    }
    const al = norm(el.getAttribute('aria-label'));
    if (al) return al;
    if (el.labels && el.labels.length > 0) {
      const txt = norm(el.labels[0].innerText);
      if (txt) return txt;
    }
    if (el.id && rootNode && rootNode.querySelector) {
      try {
        const lbl = rootNode.querySelector(`label[for="${CSS.escape(el.id)}"]`);
        const txt = lbl ? norm(lbl.innerText) : '';
        if (txt) return txt;
      } catch {}
    }
    const wrap = el.closest ? el.closest('label') : null;
    if (wrap && wrap !== el) {
      const clone = wrap.cloneNode(true);
      clone.querySelectorAll('input,select,textarea').forEach((n) => n.remove());
      const txt = norm(clone.innerText || clone.textContent);
      if (txt) return txt;
    }
    return '';
  };
  const buildShadowCssPath = (target) => {
    const segments = [];
    let cur = target;
    let depth = 0;
    while (cur && depth < 12) {
      const parts = [];
      let el = cur;
      while (el && el.nodeType === 1 && el !== document.body && el !== document.documentElement && parts.length < 6) {
        const root = el.getRootNode ? el.getRootNode() : document;
        if (isStableCssId(el.id) && root.querySelectorAll && root.querySelectorAll('#' + CSS.escape(el.id)).length === 1) {
          parts.unshift('#' + el.id);
          el = null;
          break;
        }
        let seg = el.tagName.toLowerCase();
        const p = el.parentElement || (el.parentNode && el.parentNode.nodeType === 11 ? el.parentNode : null);
        if (p && p.children) {
          const same = Array.from(p.children).filter((c) => c.tagName === el.tagName);
          if (same.length > 1) seg += `:nth-of-type(${same.indexOf(el) + 1})`;
        }
        parts.unshift(seg);
        el = el.parentElement;
      }
      if (parts.length) segments.unshift(parts.join(' > '));
      const root = cur.getRootNode ? cur.getRootNode() : null;
      if (root && root.nodeType === 11 && root.host) {
        cur = root.host;
        depth++;
      } else {
        break;
      }
    }
    return segments.join(' ');
  };
  const withNth = (base, matches, el) => {
    if (matches.length === 1 && matches[0] === el) return base;
    const idx = matches.indexOf(el);
    return idx >= 0 ? `${base}.nth(${idx})` : null;
  };
  const toLocator = (el) => {
    if (!el || el.nodeType !== 1) return "page.locator('body')";
    const pool = allOpenElements();
    const testId = el.getAttribute('data-testid');
    if (testId) {
      const hit = withNth(`page.getByTestId(${esc(testId)})`, pool.filter((n) => n.getAttribute('data-testid') === testId), el);
      if (hit) return hit;
    }
    for (const attr of ['data-test', 'data-cy']) {
      const v = el.getAttribute(attr);
      if (v && /^[^\r\n"\\]+$/.test(v)) {
        const hit = withNth(`page.locator(${esc(`[${attr}="${v}"]`)})`, pool.filter((n) => n.getAttribute(attr) === v), el);
        if (hit) return hit;
      }
    }
    if (isStableCssId(el.id) && pool.filter((n) => n.id === el.id).length === 1) {
      return `page.locator(${esc('#' + el.id)})`;
    }
    const tag = el.tagName.toLowerCase();
    const isControl = tag === 'input' || tag === 'textarea' || tag === 'select';
    const lbl = getLabelText(el);
    if (isControl && lbl && lbl.length < 80) {
      const lblLc = lbl.toLowerCase();
      const controls = pool.filter((n) => ['INPUT', 'TEXTAREA', 'SELECT'].includes(n.tagName));
      const subLbl = controls.filter((n) => getLabelText(n).toLowerCase().includes(lblLc));
      if (subLbl.length === 1 && subLbl[0] === el) return `page.getByLabel(${esc(lbl)})`;
      const exactLbl = controls.filter((n) => getLabelText(n) === lbl);
      if (exactLbl.length === 1 && exactLbl[0] === el) return `page.getByLabel(${esc(lbl)}, { exact: true })`;
    }
    const ph = el.getAttribute('placeholder');
    if (ph) {
      const phLc = ph.toLowerCase();
      const subPh = pool.filter((n) => (n.getAttribute('placeholder') || '').toLowerCase().includes(phLc));
      if (subPh.length === 1 && subPh[0] === el) return `page.getByPlaceholder(${esc(ph)})`;
      const hit = withNth(`page.getByPlaceholder(${esc(ph)}, { exact: true })`, pool.filter((n) => n.getAttribute('placeholder') === ph), el);
      if (hit) return hit;
    }
    const role = inferNativeRole(el);
    const accNameOf = (n) => getLabelText(n) || norm(n.getAttribute('placeholder')) || (!['INPUT', 'TEXTAREA', 'SELECT'].includes(n.tagName) && !isSecretField(n) ? norm(n.innerText) : '');
    const accText = accNameOf(el);
    if (role && accText && accText.length < 60) {
      const accLc = accText.toLowerCase();
      const sameRoleSub = pool.filter((n) => inferNativeRole(n) === role && accNameOf(n).toLowerCase().includes(accLc));
      if (sameRoleSub.length === 1 && sameRoleSub[0] === el) return `page.getByRole(${esc(role)}, { name: ${esc(accText)} })`;
      const sameRole = pool.filter((n) => inferNativeRole(n) === role && accNameOf(n) === accText);
      const hit = withNth(`page.getByRole(${esc(role)}, { name: ${esc(accText)}, exact: true })`, sameRole, el);
      if (hit) return hit;
    }
    const nameAttr = el.getAttribute('name');
    if (nameAttr && /^[A-Za-z0-9_.-]+$/.test(nameAttr)) {
      const hit = withNth(
        `page.locator(${esc(tag + '[name="' + nameAttr + '"]')})`,
        pool.filter((n) => n.tagName.toLowerCase() === tag && n.getAttribute('name') === nameAttr),
        el
      );
      if (hit) return hit;
    }
    if (!isControl && !isSecretField(el)) {
      const text = norm(el.innerText);
      if (text && text.length < 60) {
        const textLc = text.toLowerCase();
        const subTxt = pool.filter((n) => norm(n.innerText).toLowerCase().includes(textLc));
        if (subTxt.length === 1 && subTxt[0] === el) return `page.getByText(${esc(text)})`;
        if (pool.filter((n) => norm(n.innerText) === text).length === 1) {
          return `page.getByText(${esc(text)}, { exact: true })`;
        }
      }
    }
    if (el.id && pool.filter((n) => n.id === el.id).length === 1) {
      return `page.locator(${esc('[id=' + JSON.stringify(el.id) + ']')})`;
    }
    const path = buildShadowCssPath(el);
    if (path) {
      return `page.locator(${esc(path)})`;
    }
    return `page.locator(${esc(tag)})`;
  };
  const targetFromEvent = (e) => (e.composedPath && e.composedPath()[0]) || e.target;
  const isTextLikeInput = (el) => {
    if (!el || el.nodeType !== 1) return false;
    const tag = el.tagName.toLowerCase();
    if (tag === 'textarea') return true;
    return tag === 'input' && el.type !== 'checkbox' && el.type !== 'radio' && el.type !== 'button' && el.type !== 'submit' && el.type !== 'file';
  };
  const seenEvents = new WeakSet();
  const onceEvent = (e) => {
    if (seenEvents.has(e)) return false;
    seenEvents.add(e);
    return true;
  };
  const onClick = (e) => {
    if (!onceEvent(e)) return;
    const raw = targetFromEvent(e);
    const el = raw && raw.closest ? raw.closest('button,a,input,select,textarea,[role=button],[role=link]') : raw;
    if (!el) return;
    const tag = el.tagName.toLowerCase();
    if (tag === 'input' && (el.type === 'checkbox' || el.type === 'radio')) {
      pushEv({ kind: 'check', locator: toLocator(el), checked: !!el.checked, url: location.href });
      return;
    }
    if (tag === 'input' || tag === 'textarea' || tag === 'select') return;
    pushEv({ kind: 'click', locator: toLocator(el), url: location.href });
  };
  const onInput = (e) => {
    if (!onceEvent(e)) return;
    const el = targetFromEvent(e);
    if (!isTextLikeInput(el)) return;
    const secret = isSecretField(el);
    lastFilledByEl.set(el, secret ? '\u0000secret' : el.value);
    pushEv(secret
      ? { kind: 'fill', locator: toLocator(el), value: '', secret: true, url: location.href }
      : { kind: 'fill', locator: toLocator(el), value: el.value, url: location.href });
  };
  const onChange = (e) => {
    if (!onceEvent(e)) return;
    const el = targetFromEvent(e);
    if (!el || el.nodeType !== 1) return;
    const tag = el.tagName.toLowerCase();
    if (tag === 'select') {
      const secret = isSecretField(el);
      pushEv(secret
        ? { kind: 'select', locator: toLocator(el), value: '', secret: true, url: location.href }
        : { kind: 'select', locator: toLocator(el), value: el.value, url: location.href });
    } else if (isTextLikeInput(el)) {
      const secret = isSecretField(el);
      const seenValue = secret ? '\u0000secret' : el.value;
      if (lastFilledByEl.get(el) === seenValue) return;
      lastFilledByEl.set(el, seenValue);
      pushEv(secret
        ? { kind: 'fill', locator: toLocator(el), value: '', secret: true, url: location.href }
        : { kind: 'fill', locator: toLocator(el), value: el.value, url: location.href });
    }
  };
  const onKeyDown = (e) => {
    if (!onceEvent(e)) return;
    const el = targetFromEvent(e);
    if (e.key === 'Enter' && el && el.nodeType === 1) {
      pushEv({ kind: 'press', locator: toLocator(el), key: 'Enter', url: location.href });
    }
  };
  // `change` (and non-composed synthetic events) do not cross a shadow boundary to `document`,
  // so every open shadow root gets the same capture listeners.
  const listenedRoots = new WeakSet();
  const bindRoot = (root) => {
    if (!root || listenedRoots.has(root)) return;
    listenedRoots.add(root);
    root.addEventListener('click', onClick, true);
    root.addEventListener('input', onInput, true);
    root.addEventListener('change', onChange, true);
    root.addEventListener('keydown', onKeyDown, true);
    try {
      if (root.querySelectorAll) {
        root.querySelectorAll('*').forEach((n) => { if (n.shadowRoot) bindRoot(n.shadowRoot); });
      }
      new MutationObserver((records) => {
        for (const r of records) {
          r.addedNodes.forEach((n) => {
            if (n.nodeType === 1) {
              if (n.shadowRoot) bindRoot(n.shadowRoot);
              if (n.querySelectorAll) n.querySelectorAll('*').forEach((c) => { if (c.shadowRoot) bindRoot(c.shadowRoot); });
            }
          });
        }
      }).observe(root, { subtree: true, childList: true });
    } catch {}
  };
  try {
    const seen = (window.__prSecretSeen = window.__prSecretSeen || new WeakSet());
    const isPw = (n) => n && n.nodeType === 1 && n.tagName === 'INPUT' && (n.getAttribute('type') || '').toLowerCase() === 'password';
    const origSetAttr = Element.prototype.setAttribute;
    if (typeof origSetAttr === 'function') {
      Element.prototype.setAttribute = function setAttribute(name, val) {
        if (this && this.tagName === 'INPUT' && String(name || '').toLowerCase() === 'type') {
          if (isPw(this) || String(val || '').toLowerCase() === 'password') seen.add(this);
        }
        return origSetAttr.apply(this, arguments);
      };
    }
    const typeDesc = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'type');
    if (typeDesc && typeDesc.set) {
      Object.defineProperty(HTMLInputElement.prototype, 'type', {
        configurable: true,
        enumerable: typeDesc.enumerable,
        get: typeDesc.get,
        set(v) {
          if (isPw(this) || String(v || '').toLowerCase() === 'password') seen.add(this);
          return typeDesc.set.call(this, v);
        },
      });
    }
    const origAttach = Element.prototype.attachShadow;
    if (typeof origAttach === 'function') {
      Element.prototype.attachShadow = function attachShadow(init) {
        const sr = origAttach.apply(this, arguments);
        if (init && init.mode === 'open') {
          isSecretField(sr);
          bindRoot(sr);
        }
        return sr;
      };
    }
  } catch {}
  bindRoot(document);
})();
