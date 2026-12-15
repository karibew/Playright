// Acme Tasks: a tiny multi-page app served with node:http only.
// Data lives in memory, partitioned by the `x-acme-namespace` request header
// so that parallel test workers never see each other's writes.
import http from 'node:http';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const publicDir = path.join(here, '..', 'public');
const seed = JSON.parse(fs.readFileSync(path.join(here, 'seed.json'), 'utf8'));

const PORT = Number(process.env.PORT || 4173);
const SESSION_COOKIE = 'acme_session';
const SESSION_SECRET = crypto.randomBytes(32);
const REMEMBER_SECONDS = 60 * 60 * 24 * 30;
const STATUSES = ['planned', 'active', 'on-hold', 'done'];
const PRIORITIES = ['low', 'medium', 'high'];

// ---------------------------------------------------------------------------
// In-memory store, one copy of the seed per namespace.
// ---------------------------------------------------------------------------
const stores = new Map();

function freshStore() {
  const projects = structuredClone(seed.projects);
  return {
    projects,
    nextProjectId: Math.max(...projects.map((p) => p.id)) + 1,
    files: [],
    nextFileId: 1,
    accountDeletion: null,
  };
}

function namespaceOf(req) {
  const raw = String(req.headers['x-acme-namespace'] || 'default');
  return /^[\w-]{1,80}$/.test(raw) ? raw : 'default';
}

function storeFor(req) {
  const ns = namespaceOf(req);
  if (!stores.has(ns)) stores.set(ns, freshStore());
  return stores.get(ns);
}

// ---------------------------------------------------------------------------
// Sessions: stateless signed cookie (email + HMAC).
// ---------------------------------------------------------------------------
function sign(value) {
  return crypto.createHmac('sha256', SESSION_SECRET).update(value).digest('base64url');
}

function makeSessionToken(email) {
  const payload = Buffer.from(email).toString('base64url');
  return `${payload}.${sign(payload)}`;
}

function parseCookies(req) {
  const out = {};
  for (const part of String(req.headers.cookie || '').split(';')) {
    const idx = part.indexOf('=');
    if (idx < 0) continue;
    out[part.slice(0, idx).trim()] = decodeURIComponent(part.slice(idx + 1).trim());
  }
  return out;
}

function currentUser(req) {
  const token = parseCookies(req)[SESSION_COOKIE];
  if (!token) return null;
  const [payload, mac] = token.split('.');
  if (!payload || !mac) return null;
  const expected = sign(payload);
  if (mac.length !== expected.length || !crypto.timingSafeEqual(Buffer.from(mac), Buffer.from(expected))) return null;
  const email = Buffer.from(payload, 'base64url').toString('utf8');
  const user = seed.users.find((u) => u.email === email);
  return user ? publicUser(user) : null;
}

function publicUser(user) {
  return { id: user.id, email: user.email, name: user.name };
}

// ---------------------------------------------------------------------------
// HTTP helpers
// ---------------------------------------------------------------------------
function send(res, status, body, headers = {}) {
  res.writeHead(status, headers);
  res.end(body);
}

function json(res, status, data, headers = {}) {
  send(res, status, JSON.stringify(data), {
    'content-type': 'application/json; charset=utf-8',
    'cache-control': 'no-store',
    ...headers,
  });
}

function readBody(req) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    req.on('data', (c) => chunks.push(c));
    req.on('end', () => resolve(Buffer.concat(chunks)));
    req.on('error', reject);
  });
}

async function readJson(req) {
  const raw = await readBody(req);
  if (!raw.length) return {};
  try {
    return JSON.parse(raw.toString('utf8'));
  } catch {
    return null;
  }
}

const MIME = {
  '.html': 'text/html; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.js': 'text/javascript; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.json': 'application/json; charset=utf-8',
};

function serveFile(res, filePath, status = 200) {
  const resolved = path.resolve(filePath);
  if (!resolved.startsWith(publicDir)) return send(res, 403, 'Forbidden');
  fs.readFile(resolved, (err, data) => {
    if (err) return send(res, 404, 'Not found', { 'content-type': 'text/plain' });
    send(res, status, data, { 'content-type': MIME[path.extname(resolved)] || 'application/octet-stream' });
  });
}

function projectSummary(p) {
  return {
    id: p.id,
    name: p.name,
    owner: p.owner,
    status: p.status,
    priority: p.priority,
    due: p.due,
    taskCount: p.tasks.length,
    openTaskCount: p.tasks.filter((t) => !t.done).length,
  };
}

function validateProject(input, { partial }) {
  const errors = {};
  if (!partial || 'name' in input) {
    if (typeof input.name !== 'string' || !input.name.trim()) errors.name = 'Name is required';
    else if (input.name.length > 80) errors.name = 'Name must be 80 characters or fewer';
  }
  if ('status' in input && !STATUSES.includes(input.status)) errors.status = 'Unknown status';
  if ('priority' in input && !PRIORITIES.includes(input.priority)) errors.priority = 'Unknown priority';
  if ('due' in input && input.due && !/^\d{4}-\d{2}-\d{2}$/.test(input.due)) errors.due = 'Use YYYY-MM-DD';
  if ('description' in input && String(input.description).length > 500) errors.description = 'Too long';
  if ('tags' in input && !Array.isArray(input.tags)) errors.tags = 'Tags must be a list';
  return errors;
}

function pick(input, keys) {
  const out = {};
  for (const k of keys) if (k in input) out[k] = input[k];
  return out;
}

function csvCell(value) {
  const s = String(value ?? '');
  return /[",\n]/.test(s) ? `"${s.replaceAll('"', '""')}"` : s;
}

// ---------------------------------------------------------------------------
// API
// ---------------------------------------------------------------------------
async function handleApi(req, res, url) {
  const { pathname } = url;
  const method = req.method;
  const requestId = req.headers['x-request-id'] || crypto.randomUUID();
  res.setHeader('x-request-id', requestId);

  if (pathname === '/api/health' && method === 'GET') return json(res, 200, { status: 'ok' });

  if (pathname === '/api/reset' && method === 'POST') {
    stores.set(namespaceOf(req), freshStore());
    return send(res, 204, '');
  }

  if (pathname === '/api/login' && method === 'POST') {
    const body = await readJson(req);
    if (!body || !body.email || !body.password) return json(res, 400, { error: 'Email and password are required' });
    const user = seed.users.find((u) => u.email === String(body.email).toLowerCase() && u.password === body.password);
    if (!user) return json(res, 401, { error: 'Invalid email or password' });
    const attrs = [`${SESSION_COOKIE}=${makeSessionToken(user.email)}`, 'Path=/', 'HttpOnly', 'SameSite=Lax'];
    if (body.remember) attrs.push(`Max-Age=${REMEMBER_SECONDS}`);
    return json(res, 200, { user: publicUser(user) }, { 'set-cookie': attrs.join('; ') });
  }

  if (pathname === '/api/logout' && method === 'POST') {
    return send(res, 204, '', { 'set-cookie': `${SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0` });
  }

  const user = currentUser(req);
  if (!user) return json(res, 401, { error: 'Authentication required' });
  const store = storeFor(req);

  if (pathname === '/api/me' && method === 'GET') return json(res, 200, user);

  if (pathname === '/api/stats' && method === 'GET') {
    const tasks = store.projects.flatMap((p) => p.tasks);
    return json(res, 200, {
      openTasks: tasks.filter((t) => !t.done).length,
      completedTasks: tasks.filter((t) => t.done).length,
      activeProjects: store.projects.filter((p) => p.status === 'active').length,
      sprint: seed.sprint,
    });
  }

  if (pathname === '/api/projects/export.csv' && method === 'GET') {
    const rows = [['id', 'name', 'owner', 'status', 'priority', 'due', 'open_tasks']];
    for (const p of store.projects) {
      const s = projectSummary(p);
      rows.push([s.id, s.name, s.owner, s.status, s.priority, s.due, s.openTaskCount]);
    }
    const body = rows.map((r) => r.map(csvCell).join(',')).join('\n') + '\n';
    return send(res, 200, body, {
      'content-type': 'text/csv; charset=utf-8',
      'content-disposition': 'attachment; filename="acme-projects.csv"',
    });
  }

  if (pathname === '/api/projects' && method === 'GET') {
    const q = (url.searchParams.get('q') || '').toLowerCase();
    const list = store.projects.filter((p) => !q || p.name.toLowerCase().includes(q)).map(projectSummary);
    return json(res, 200, list);
  }

  if (pathname === '/api/projects' && method === 'POST') {
    const body = await readJson(req);
    if (!body) return json(res, 400, { error: 'Invalid JSON' });
    const errors = validateProject(body, { partial: false });
    if (Object.keys(errors).length) return json(res, 422, { errors });
    const project = {
      id: store.nextProjectId++,
      name: body.name.trim(),
      owner: body.owner || user.name,
      status: body.status || 'planned',
      priority: body.priority || 'medium',
      due: body.due || '',
      tags: body.tags || [],
      description: body.description || '',
      tasks: (body.tasks || []).map((t, i) => ({ id: i + 1, title: String(t.title), done: Boolean(t.done) })),
    };
    store.projects.push(project);
    return json(res, 201, project, { location: `/api/projects/${project.id}` });
  }

  let m = pathname.match(/^\/api\/projects\/(\d+)$/);
  if (m) {
    const project = store.projects.find((p) => p.id === Number(m[1]));
    if (!project) return json(res, 404, { error: 'Project not found' });
    if (method === 'GET') return json(res, 200, project);
    if (method === 'PUT') {
      const body = await readJson(req);
      if (!body) return json(res, 400, { error: 'Invalid JSON' });
      const errors = validateProject(body, { partial: true });
      if (Object.keys(errors).length) return json(res, 422, { errors });
      Object.assign(project, pick(body, ['name', 'status', 'priority', 'due', 'tags', 'description', 'owner']));
      if (typeof project.name === 'string') project.name = project.name.trim();
      return json(res, 200, project);
    }
    if (method === 'DELETE') {
      store.projects = store.projects.filter((p) => p !== project);
      return send(res, 204, '');
    }
  }

  m = pathname.match(/^\/api\/projects\/(\d+)\/tasks$/);
  if (m && method === 'POST') {
    const project = store.projects.find((p) => p.id === Number(m[1]));
    if (!project) return json(res, 404, { error: 'Project not found' });
    const body = await readJson(req);
    if (!body || typeof body.title !== 'string' || !body.title.trim()) {
      return json(res, 422, { errors: { title: 'Title is required' } });
    }
    const task = { id: Math.max(0, ...project.tasks.map((t) => t.id)) + 1, title: body.title.trim(), done: false };
    project.tasks.push(task);
    return json(res, 201, task);
  }

  m = pathname.match(/^\/api\/projects\/(\d+)\/tasks\/(\d+)$/);
  if (m) {
    const project = store.projects.find((p) => p.id === Number(m[1]));
    const task = project?.tasks.find((t) => t.id === Number(m[2]));
    if (!task) return json(res, 404, { error: 'Task not found' });
    if (method === 'PUT') {
      const body = await readJson(req);
      if (!body) return json(res, 400, { error: 'Invalid JSON' });
      if ('done' in body) task.done = Boolean(body.done);
      if (typeof body.title === 'string' && body.title.trim()) task.title = body.title.trim();
      return json(res, 200, task);
    }
    if (method === 'DELETE') {
      project.tasks = project.tasks.filter((t) => t !== task);
      return send(res, 204, '');
    }
  }

  if (pathname === '/api/files' && method === 'GET') return json(res, 200, store.files);

  if (pathname === '/api/files' && method === 'POST') {
    const raw = await readBody(req);
    let form;
    try {
      form = await new Request('http://local/upload', {
        method: 'POST',
        headers: { 'content-type': req.headers['content-type'] || '' },
        body: raw,
      }).formData();
    } catch {
      return json(res, 400, { error: 'Expected multipart/form-data' });
    }
    const added = [];
    for (const file of form.getAll('files')) {
      if (typeof file === 'string') continue;
      const entry = { id: store.nextFileId++, name: file.name, size: file.size, type: file.type || 'application/octet-stream' };
      store.files.push(entry);
      added.push(entry);
    }
    if (!added.length) return json(res, 422, { error: 'No files received' });
    return json(res, 201, added);
  }

  m = pathname.match(/^\/api\/files\/(\d+)$/);
  if (m && method === 'DELETE') {
    const before = store.files.length;
    store.files = store.files.filter((f) => f.id !== Number(m[1]));
    return before === store.files.length ? json(res, 404, { error: 'File not found' }) : send(res, 204, '');
  }

  if (pathname === '/api/account' && method === 'DELETE') {
    store.accountDeletion = 'scheduled';
    return json(res, 202, { status: 'scheduled' });
  }

  return json(res, 404, { error: 'Not found' });
}

// ---------------------------------------------------------------------------
// Pages
// ---------------------------------------------------------------------------
const PROTECTED_PAGES = {
  '/dashboard': 'dashboard.html',
  '/settings': 'settings.html',
  '/reports': 'reports.html',
  '/reports/frame': 'reports-frame.html',
  '/reports/chart': 'reports-chart.html',
  '/files': 'files.html',
};
const PUBLIC_PAGES = { '/login': 'login.html', '/help': 'help.html' };

function handlePage(req, res, url) {
  const { pathname } = url;
  if (pathname === '/') return send(res, 302, '', { location: '/dashboard' });
  if (pathname.startsWith('/assets/')) return serveFile(res, path.join(publicDir, pathname));
  if (PUBLIC_PAGES[pathname]) return serveFile(res, path.join(publicDir, 'pages', PUBLIC_PAGES[pathname]));

  const page = PROTECTED_PAGES[pathname] || (/^\/projects\/\d+$/.test(pathname) ? 'project.html' : null);
  if (!page) return serveFile(res, path.join(publicDir, 'pages', 'not-found.html'), 404);
  if (!currentUser(req)) {
    return send(res, 302, '', { location: `/login?next=${encodeURIComponent(pathname)}` });
  }
  return serveFile(res, path.join(publicDir, 'pages', page));
}

const server = http.createServer(async (req, res) => {
  const url = new URL(req.url, `http://${req.headers.host || 'localhost'}`);
  try {
    if (url.pathname.startsWith('/api/')) return await handleApi(req, res, url);
    return handlePage(req, res, url);
  } catch (err) {
    console.error(err);
    if (!res.headersSent) json(res, 500, { error: 'Internal error' });
  }
});

server.listen(PORT, '127.0.0.1', () => {
  console.log(`Acme Tasks listening on http://127.0.0.1:${PORT}`);
});
