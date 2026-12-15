// Shared shell for authenticated pages: header, account menu, preferences, toasts, API helper.

export const LOGO_SVG = `
<svg role="img" aria-label="Acme Tasks logo" viewBox="0 0 32 32" width="28" height="28" xmlns="http://www.w3.org/2000/svg">
  <rect x="1" y="1" width="30" height="30" rx="7" fill="#2563eb"/>
  <path d="M9 16.5l4.5 4.5L23 11" fill="none" stroke="#ffffff" stroke-width="3.2" stroke-linecap="round" stroke-linejoin="round"/>
</svg>`;

const PREFS_KEY = 'acme:preferences';
export const DEFAULT_PREFS = Object.freeze({
  emailNotifications: true,
  weeklyDigest: false,
  theme: 'system',
  compact: false,
});

export function loadPrefs() {
  try {
    return { ...DEFAULT_PREFS, ...JSON.parse(localStorage.getItem(PREFS_KEY) || '{}') };
  } catch {
    return { ...DEFAULT_PREFS };
  }
}

export function savePrefs(prefs) {
  localStorage.setItem(PREFS_KEY, JSON.stringify(prefs));
  applyPrefs(prefs);
}

export function applyPrefs(prefs) {
  if (prefs.theme === 'system') document.documentElement.removeAttribute('data-theme');
  else document.documentElement.setAttribute('data-theme', prefs.theme);
  document.body.classList.toggle('compact', Boolean(prefs.compact));
}

export async function api(path, options = {}) {
  const init = { ...options, headers: { ...(options.headers || {}) } };
  if (init.body && typeof init.body !== 'string' && !(init.body instanceof FormData)) {
    init.body = JSON.stringify(init.body);
    init.headers['content-type'] = 'application/json';
  }
  const res = await fetch(path, init);
  if (res.status === 401) {
    location.href = `/login?next=${encodeURIComponent(location.pathname)}`;
    throw new Error('Not authenticated');
  }
  const data = res.status === 204 ? null : await res.json();
  if (!res.ok) {
    const err = new Error(data?.error || `Request failed with ${res.status}`);
    err.status = res.status;
    err.data = data;
    throw err;
  }
  return data;
}

let toastRegion;
export function toast(message) {
  if (!toastRegion) {
    toastRegion = document.createElement('div');
    toastRegion.className = 'toast-region';
    toastRegion.setAttribute('role', 'status');
    toastRegion.setAttribute('aria-live', 'polite');
    document.body.append(toastRegion);
  }
  const el = document.createElement('div');
  el.className = 'toast';
  el.textContent = message;
  toastRegion.append(el);
  setTimeout(() => el.remove(), 6000);
}

function renderHeader() {
  const here = location.pathname;
  const current = (href) => (here === href ? ' aria-current="page"' : '');
  const header = document.createElement('header');
  header.className = 'topbar';
  header.innerHTML = `
    <a class="brand" href="/dashboard">${LOGO_SVG}<span>Acme Tasks</span></a>
    <button class="nav-toggle secondary" type="button" aria-expanded="false" aria-controls="primary-nav">Menu</button>
    <nav id="primary-nav" aria-label="Primary">
      <ul>
        <li><a href="/dashboard"${current('/dashboard')}>Dashboard</a></li>
        <li class="has-submenu">
          <button class="submenu-trigger" type="button" aria-haspopup="true">Workspace</button>
          <ul class="submenu">
            <li><a href="/reports"${current('/reports')}>Reports</a></li>
            <li><a href="/files"${current('/files')}>Files</a></li>
          </ul>
        </li>
        <li><a href="/settings"${current('/settings')}>Settings</a></li>
        <li><a href="/help" target="_blank" rel="noopener">Help</a></li>
      </ul>
    </nav>
    <div class="account">
      <button id="account-button" class="account-button" type="button" aria-haspopup="menu" aria-expanded="false" aria-controls="account-menu">
        <span data-testid="current-user">Account</span>
      </button>
      <ul id="account-menu" class="menu" role="menu" aria-labelledby="account-button" hidden>
        <li role="none"><a role="menuitem" href="/settings" tabindex="-1">Preferences</a></li>
        <li role="none"><a role="menuitem" href="/help" target="_blank" tabindex="-1">Help center</a></li>
        <li role="none"><button role="menuitem" type="button" tabindex="-1" data-action="sign-out">Sign out</button></li>
      </ul>
    </div>`;
  const skip = document.createElement('a');
  skip.className = 'skip-link';
  skip.href = '#main-content';
  skip.textContent = 'Skip to main content';
  document.body.prepend(skip, header);

  const navToggle = header.querySelector('.nav-toggle');
  const nav = header.querySelector('#primary-nav');
  navToggle.addEventListener('click', () => {
    const open = navToggle.getAttribute('aria-expanded') !== 'true';
    navToggle.setAttribute('aria-expanded', String(open));
    nav.classList.toggle('open', open);
  });

  setupAccountMenu(header);
}

function setupAccountMenu(header) {
  const button = header.querySelector('#account-button');
  const menu = header.querySelector('#account-menu');
  const items = () => [...menu.querySelectorAll('[role="menuitem"]')];

  const open = (focusIndex = 0) => {
    menu.hidden = false;
    button.setAttribute('aria-expanded', 'true');
    items()[focusIndex]?.focus();
  };
  const close = ({ restoreFocus } = { restoreFocus: true }) => {
    if (menu.hidden) return;
    menu.hidden = true;
    button.setAttribute('aria-expanded', 'false');
    if (restoreFocus) button.focus();
  };

  button.addEventListener('click', () => (menu.hidden ? open() : close()));
  button.addEventListener('keydown', (e) => {
    if (e.key === 'ArrowDown') {
      e.preventDefault();
      open(0);
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      open(items().length - 1);
    }
  });
  menu.addEventListener('keydown', (e) => {
    const list = items();
    const idx = list.indexOf(document.activeElement);
    if (e.key === 'ArrowDown') {
      e.preventDefault();
      list[(idx + 1) % list.length].focus();
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      list[(idx - 1 + list.length) % list.length].focus();
    } else if (e.key === 'Home') {
      e.preventDefault();
      list[0].focus();
    } else if (e.key === 'End') {
      e.preventDefault();
      list[list.length - 1].focus();
    } else if (e.key === 'Escape') {
      e.preventDefault();
      close();
    }
  });
  menu.addEventListener('click', async (e) => {
    const item = e.target.closest('[role="menuitem"]');
    if (!item) return;
    close({ restoreFocus: false });
    if (item.dataset.action === 'sign-out') {
      await fetch('/api/logout', { method: 'POST' });
      location.href = '/login?signedOut=1';
    }
  });
  document.addEventListener('click', (e) => {
    if (!header.querySelector('.account').contains(e.target)) close({ restoreFocus: false });
  });
}

function renderFooter() {
  const footer = document.createElement('footer');
  footer.className = 'site-footer';
  footer.innerHTML = `<p>Acme Tasks · <a href="/help" target="_blank">Help center</a> · Build <span data-testid="build-id">2026.12</span></p>`;
  document.body.append(footer);
}

export async function initShell() {
  applyPrefs(loadPrefs());
  renderHeader();
  renderFooter();
  try {
    const me = await api('/api/me');
    document.querySelector('[data-testid="current-user"]').textContent = me.name;
    return me;
  } catch {
    return null;
  }
}
