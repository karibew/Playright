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
  const isStableCssId = (id) => {
    if (!id || !/^[A-Za-z][A-Za-z0-9_-]{0,63}$/.test(id)) return false;
    if (/^(radix-|headlessui-|react-select-|mui-|ember\d|v-\d)/i.test(id)) return false;
    return true;
  };
  const toLocator = (el) => {
    if (!el || el.nodeType !== 1) return "page.locator('body')";
    const tid = el.getAttribute('data-testid') || el.getAttribute('data-test') || el.getAttribute('data-cy');
    if (tid) return `page.getByTestId(${esc(tid)})`;
    if (isStableCssId(el.id)) return `page.locator(${esc('#' + el.id)})`;
    if (el.labels && el.labels.length > 0 && el.labels[0].innerText.trim()) {
      return `page.getByLabel(${esc(el.labels[0].innerText.trim())})`;
    }
    const ph = el.getAttribute('placeholder');
    if (ph) return `page.getByPlaceholder(${esc(ph)})`;
    const tag = el.tagName.toLowerCase();
    const role = el.getAttribute('role') || (tag === 'button' ? 'button' : tag === 'a' ? 'link' : '');
    const text = (el.innerText || el.getAttribute('aria-label') || '').trim();
    if (role && text && text.length < 60) {
      return `page.getByRole(${esc(role)}, { name: ${esc(text)} })`;
    }
    const nameAttr = el.getAttribute('name');
    if (nameAttr && /^[A-Za-z0-9_.-]+$/.test(nameAttr)) {
      return `page.locator(${esc(tag + '[name="' + nameAttr + '"]')})`;
    }
    if (text && text.length < 60) return `page.getByText(${esc(text)})`;
    if (el.id) return `page.locator(${esc('[id=' + JSON.stringify(el.id) + ']')})`;
    return `page.locator(${esc(tag)})`;
  };
  const targetFromEvent = (e) => (e.composedPath && e.composedPath()[0]) || e.target;
  const isTextLikeInput = (el) => {
    if (!el || el.nodeType !== 1) return false;
    const tag = el.tagName.toLowerCase();
    if (tag === 'textarea') return true;
    return tag === 'input' && el.type !== 'checkbox' && el.type !== 'radio' && el.type !== 'button' && el.type !== 'submit' && el.type !== 'file';
  };
  document.addEventListener('click', (e) => {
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
  }, true);
  document.addEventListener('input', (e) => {
    const el = targetFromEvent(e);
    if (!isTextLikeInput(el)) return;
    lastFilledByEl.set(el, isSecretField(el) ? '\u0000secret' : el.value);
    pushEv(isSecretField(el)
      ? { kind: 'fill', locator: toLocator(el), value: '', secret: true, url: location.href }
      : { kind: 'fill', locator: toLocator(el), value: el.value, url: location.href });
  }, true);
  document.addEventListener('change', (e) => {
    const el = targetFromEvent(e);
    if (!el || el.nodeType !== 1) return;
    const tag = el.tagName.toLowerCase();
    if (tag === 'select') {
      pushEv(isSecretField(el)
        ? { kind: 'select', locator: toLocator(el), value: '', secret: true, url: location.href }
        : { kind: 'select', locator: toLocator(el), value: el.value, url: location.href });
    } else if (isTextLikeInput(el)) {
      const seenValue = isSecretField(el) ? '\u0000secret' : el.value;
      if (lastFilledByEl.get(el) === seenValue) return;
      lastFilledByEl.set(el, seenValue);
      pushEv(isSecretField(el)
      ? { kind: 'fill', locator: toLocator(el), value: '', secret: true, url: location.href }
      : { kind: 'fill', locator: toLocator(el), value: el.value, url: location.href });
    }
  }, true);
  document.addEventListener('keydown', (e) => {
    const el = targetFromEvent(e);
    if (e.key === 'Enter' && el && el.nodeType === 1) {
      pushEv({ kind: 'press', locator: toLocator(el), key: 'Enter', url: location.href });
    }
  }, true);
})();
