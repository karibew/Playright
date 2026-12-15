import { api, initShell, toast } from '/assets/app.js';

const STATUS_LABELS = { planned: 'Planned', active: 'Active', 'on-hold': 'On hold', done: 'Done' };
const tbody = document.querySelector('#projects-table tbody');
const search = document.getElementById('project-search');
const resultCount = document.getElementById('result-count');
const empty = document.getElementById('projects-empty');
const rowMenu = document.getElementById('row-menu');

let projects = [];
let sort = { key: null, dir: 'ascending' };
let filter = '';
let menuProjectId = null;

// ---- Today widget --------------------------------------------------------
function renderToday() {
  const now = new Date();
  const hour = now.getHours();
  document.getElementById('greeting').textContent =
    hour < 12 ? 'Good morning' : hour < 18 ? 'Good afternoon' : 'Good evening';
  const time = document.getElementById('today-date');
  const pad = (n) => String(n).padStart(2, '0');
  time.dateTime = `${now.getFullYear()}-${pad(now.getMonth() + 1)}-${pad(now.getDate())}`;
  time.textContent = new Intl.DateTimeFormat(navigator.language, {
    weekday: 'long', day: 'numeric', month: 'long', year: 'numeric',
  }).format(now);
}

function renderSprint(sprint) {
  const el = document.getElementById('sprint-countdown');
  if (!sprint) {
    el.textContent = '';
    return;
  }
  const now = new Date();
  const today = Date.UTC(now.getFullYear(), now.getMonth(), now.getDate());
  const [y, m, d] = sprint.endsOn.split('-').map(Number);
  const days = Math.round((Date.UTC(y, m - 1, d) - today) / 86_400_000);
  if (days > 1) el.textContent = `${sprint.name} ends in ${days} days`;
  else if (days === 1) el.textContent = `${sprint.name} ends tomorrow`;
  else if (days === 0) el.textContent = `${sprint.name} ends today`;
  else el.textContent = `${sprint.name} ended ${-days} days ago`;
}

// ---- Stats ---------------------------------------------------------------
async function loadStats() {
  const list = document.querySelector('.stats');
  const error = document.getElementById('stats-error');
  list.setAttribute('aria-busy', 'true');
  try {
    const stats = await api('/api/stats');
    error.hidden = true;
    document.querySelector('[data-testid="stat-open"] .stat-value').textContent = stats.openTasks;
    document.querySelector('[data-testid="stat-completed"] .stat-value').textContent = stats.completedTasks;
    document.querySelector('[data-testid="stat-active"] .stat-value').textContent = stats.activeProjects;
    renderSprint(stats.sprint);
  } catch (err) {
    console.error('[acme] failed to load stats', err.message);
    error.hidden = false;
  } finally {
    list.setAttribute('aria-busy', 'false');
  }
}
document.getElementById('stats-retry').addEventListener('click', loadStats);

// ---- Projects table ------------------------------------------------------
function visibleProjects() {
  const q = filter.toLowerCase();
  const rows = projects.filter((p) => !q || p.name.toLowerCase().includes(q) || p.owner.toLowerCase().includes(q));
  if (sort.key) {
    const dir = sort.dir === 'ascending' ? 1 : -1;
    rows.sort((a, b) => {
      const av = a[sort.key];
      const bv = b[sort.key];
      if (typeof av === 'number') return (av - bv) * dir;
      return String(av).localeCompare(String(bv), 'en') * dir;
    });
  }
  return rows;
}

function renderTable() {
  const rows = visibleProjects();
  tbody.replaceChildren(
    ...rows.map((p) => {
      const tr = document.createElement('tr');
      tr.dataset.projectId = p.id;
      tr.innerHTML = `
        <td><a href="/projects/${p.id}"></a></td>
        <td></td>
        <td><span class="badge badge-${p.status}"></span></td>
        <td><time datetime="${p.due}">${p.due}</time></td>
        <td>${p.openTaskCount}</td>`;
      tr.querySelector('a').textContent = p.name;
      tr.children[1].textContent = p.owner;
      tr.querySelector('.badge').textContent = STATUS_LABELS[p.status] || p.status;
      return tr;
    }),
  );
  empty.hidden = rows.length > 0;
  resultCount.textContent = rows.length === 1 ? '1 project' : `${rows.length} projects`;
}

document.querySelectorAll('th button[data-sort]').forEach((btn) => {
  btn.addEventListener('click', () => {
    const key = btn.dataset.sort;
    sort = { key, dir: sort.key === key && sort.dir === 'ascending' ? 'descending' : 'ascending' };
    document.querySelectorAll('th[aria-sort]').forEach((th) => th.setAttribute('aria-sort', 'none'));
    btn.closest('th').setAttribute('aria-sort', sort.dir);
    renderTable();
  });
});

let debounceHandle;
search.addEventListener('input', () => {
  clearTimeout(debounceHandle);
  debounceHandle = setTimeout(() => {
    filter = search.value.trim();
    renderTable();
  }, 250);
});

async function loadProjects() {
  projects = await api('/api/projects');
  renderTable();
  console.info(`[acme] dashboard ready: ${projects.length} projects`);
}

// ---- Row context menu ----------------------------------------------------
function closeRowMenu() {
  rowMenu.hidden = true;
  menuProjectId = null;
}

tbody.addEventListener('contextmenu', (e) => {
  const tr = e.target.closest('tr');
  if (!tr) return;
  e.preventDefault();
  menuProjectId = Number(tr.dataset.projectId);
  rowMenu.style.left = `${e.clientX}px`;
  rowMenu.style.top = `${e.clientY}px`;
  rowMenu.style.right = 'auto';
  rowMenu.hidden = false;
  rowMenu.querySelector('[role="menuitem"]').focus();
});

rowMenu.addEventListener('click', async (e) => {
  const item = e.target.closest('[role="menuitem"]');
  if (!item || menuProjectId == null) return;
  const id = menuProjectId;
  closeRowMenu();
  if (item.dataset.action === 'open') location.href = `/projects/${id}`;
  if (item.dataset.action === 'copy') {
    await navigator.clipboard.writeText(`${location.origin}/projects/${id}`);
    toast('Link copied to clipboard');
  }
  if (item.dataset.action === 'done') {
    await api(`/api/projects/${id}`, { method: 'PUT', body: { status: 'done' } });
    projects = projects.map((p) => (p.id === id ? { ...p, status: 'done' } : p));
    renderTable();
    toast('Project marked as done');
  }
});
rowMenu.addEventListener('keydown', (e) => {
  if (e.key === 'Escape') closeRowMenu();
});
document.addEventListener('click', (e) => {
  if (!rowMenu.hidden && !rowMenu.contains(e.target)) closeRowMenu();
});

// ---- Tabs ----------------------------------------------------------------
const tabs = [...document.querySelectorAll('[role="tab"]')];
function selectTab(tab) {
  for (const t of tabs) {
    const selected = t === tab;
    t.setAttribute('aria-selected', String(selected));
    t.tabIndex = selected ? 0 : -1;
    document.getElementById(t.getAttribute('aria-controls')).hidden = !selected;
  }
  tab.focus();
}
tabs.forEach((tab, i) => {
  tab.addEventListener('click', () => selectTab(tab));
  tab.addEventListener('keydown', (e) => {
    if (e.key === 'ArrowRight') selectTab(tabs[(i + 1) % tabs.length]);
    if (e.key === 'ArrowLeft') selectTab(tabs[(i - 1 + tabs.length) % tabs.length]);
  });
});

// ---- Boot ----------------------------------------------------------------
renderToday();
await initShell();
await Promise.all([loadStats(), loadProjects()]);
