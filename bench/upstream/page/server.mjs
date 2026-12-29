import http from 'node:http';
import { pathToFileURL } from 'node:url';

const MAX_BODY_BYTES = 1024 * 1024; // 1 MiB safety cap for local test uploads.
const MAX_SLOW_MS = 5_000;
const EXPECTED_BASIC_AUTH = 'Basic ' + Buffer.from('user:pass').toString('base64');
const REVALIDATE_ETAG = '"v1-conformance"';

function escapeHtml(value) {
  return String(value)
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;')
    .replaceAll("'", '&#39;');
}

function sanitizeCookieToken(value) {
  return String(value ?? '').replace(/[\r\n;,\s]/g, '');
}

function parseCookies(rawHeader) {
  const cookies = {};
  if (!rawHeader) return cookies;
  for (const part of rawHeader.split(';')) {
    const idx = part.indexOf('=');
    if (idx === -1) continue;
    const key = part.slice(0, idx).trim();
    const val = part.slice(idx + 1).trim();
    if (key) cookies[key] = val;
  }
  return cookies;
}

function readBody(req) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    let total = 0;
    let settled = false;
    req.on('data', (chunk) => {
      if (settled) return;
      total += chunk.length;
      if (total > MAX_BODY_BYTES) {
        settled = true;
        const err = new Error('Payload Too Large');
        err.statusCode = 413;
        reject(err);
        req.resume();
        return;
      }
      chunks.push(chunk);
    });
    req.on('end', () => {
      if (!settled) {
        settled = true;
        resolve(Buffer.concat(chunks));
      }
    });
    req.on('error', (err) => {
      if (!settled) {
        settled = true;
        reject(err);
      }
    });
  });
}

function sendHtml(res, status, html, extraHeaders = {}) {
  res.writeHead(status, {
    'content-type': 'text/html; charset=utf-8',
    'cache-control': 'no-store',
    ...extraHeaders,
  });
  res.end(html);
}

function sendJson(res, status, data, extraHeaders = {}) {
  res.writeHead(status, {
    'content-type': 'application/json; charset=utf-8',
    'cache-control': 'no-store',
    ...extraHeaders,
  });
  res.end(JSON.stringify(data));
}

export async function startServer({ host = '127.0.0.1', port = 0 } = {}) {
  const sockets = new Set();
  const timers = new Set();

  const server = http.createServer(async (req, res) => {
    const url = new URL(req.url || '/', `http://${host}`);
    const pathname = url.pathname;

    try {
      if (pathname === '/favicon.ico') {
        res.writeHead(204);
        return res.end();
      }

      // --- HTML Navigation Pages ---
      if (pathname === '/') {
        return sendHtml(
          res,
          200,
          `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Conformance Home</title></head>
<body>
  <h1 id="title">Conformance Home</h1>
  <nav>
    <a id="link-a" href="/page-a">Go to Page A</a>
    <a id="link-b" href="/page-b">Go to Page B</a>
    <a id="link-hash" href="/hash-page">Go to Hash Page</a>
  </nav>
</body>
</html>`
        );
      }

      if (pathname === '/page-a') {
        return sendHtml(
          res,
          200,
          `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Page A</title></head>
<body>
  <h1>Page A</h1>
  <p id="marker">alpha-document</p>
  <a id="to-b" href="/page-b">Next: Page B</a>
</body>
</html>`
        );
      }

      if (pathname === '/page-b') {
        return sendHtml(
          res,
          200,
          `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Page B</title></head>
<body>
  <h1>Page B</h1>
  <p id="marker">beta-document</p>
  <a id="to-a" href="/page-a">Back: Page A</a>
</body>
</html>`
        );
      }

      if (pathname === '/hash-page') {
        return sendHtml(
          res,
          200,
          `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Hash Page</title></head>
<body>
  <h1>Hash Page</h1>
  <a id="hash-one" href="#section-1">Section 1</a>
  <a id="hash-two" href="#section-2">Section 2</a>
  <button id="push-btn" type="button" onclick="history.pushState({ step: 1 }, '', '/hash-page/pushed')">Push State</button>
  <div id="section-1">One</div>
  <div id="section-2">Two</div>
</body>
</html>`
        );
      }

      // --- Referer Echo ---
      if (pathname === '/referer') {
        const referer = req.headers.referer || '';
        return sendHtml(
          res,
          200,
          `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Referer Echo</title></head>
<body>
  <div id="referer">${escapeHtml(referer)}</div>
</body>
</html>`,
          { 'x-echo-referer': referer }
        );
      }

      if (pathname === '/api/referer') {
        return sendJson(res, 200, { referer: req.headers.referer ?? null });
      }

      // --- Redirect Chain: 302 -> 302 -> 200 ---
      if (pathname === '/redirect/1') {
        res.writeHead(302, {
          location: '/redirect/2' + url.search,
          'cache-control': 'no-store',
        });
        return res.end();
      }

      if (pathname === '/redirect/2') {
        res.writeHead(302, {
          location: '/redirect/final' + url.search,
          'cache-control': 'no-store',
        });
        return res.end();
      }

      if (pathname === '/redirect/final') {
        if (url.searchParams.get('format') === 'json') {
          return sendJson(res, 200, { landed: true, hops: 2 });
        }
        return sendHtml(
          res,
          200,
          `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Redirect Final</title></head>
<body>
  <h1>Redirect Final</h1>
  <p id="hops">2</p>
</body>
</html>`
        );
      }

      // --- JSON API & Header/Body Echo ---
      if (pathname === '/api/json') {
        return sendJson(res, 200, {
          ok: true,
          method: req.method,
          query: Object.fromEntries(url.searchParams.entries()),
        });
      }

      if (pathname === '/api/echo') {
        const rawBody = req.method === 'GET' || req.method === 'HEAD' ? Buffer.alloc(0) : await readBody(req);
        return sendJson(res, 200, {
          method: req.method,
          url: req.url,
          pathname,
          query: Object.fromEntries(url.searchParams.entries()),
          headers: req.headers,
          cookies: parseCookies(req.headers.cookie),
          body: rawBody.toString('utf8'),
        });
      }

      // --- Cookies ---
      if (pathname === '/set-cookie') {
        const name = sanitizeCookieToken(url.searchParams.get('name') || 'demo');
        const value = sanitizeCookieToken(url.searchParams.get('value') || '1');
        return sendJson(
          res,
          200,
          { name, value },
          { 'set-cookie': `${name}=${value}; Path=/` }
        );
      }

      if (pathname === '/cookies') {
        return sendJson(res, 200, {
          raw: req.headers.cookie || '',
          cookies: parseCookies(req.headers.cookie),
        });
      }

      // --- 401 Basic Auth ---
      if (pathname === '/auth/basic' || pathname === '/auth/page') {
        if (req.headers.authorization !== EXPECTED_BASIC_AUTH) {
          res.writeHead(401, {
            'www-authenticate': 'Basic realm="PageConformance"',
            'content-type': 'text/plain; charset=utf-8',
            'cache-control': 'no-store',
          });
          return res.end('Unauthorized');
        }
        if (pathname === '/auth/page') {
          return sendHtml(
            res,
            200,
            `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Protected Area</title></head>
<body><h1>Protected Area</h1><p id="user">user</p></body>
</html>`
          );
        }
        return sendJson(res, 200, { authenticated: true, user: 'user' });
      }

      // --- 304 Conditional Revalidation ---
      if (pathname === '/revalidate') {
        if (req.headers['if-none-match'] === REVALIDATE_ETAG) {
          res.writeHead(304, {
            etag: REVALIDATE_ETAG,
            'cache-control': 'no-cache',
          });
          return res.end();
        }
        res.writeHead(200, {
          'content-type': 'application/json; charset=utf-8',
          etag: REVALIDATE_ETAG,
          'cache-control': 'no-cache',
        });
        return res.end(JSON.stringify({ version: 1, payload: 'fresh-payload' }));
      }

      // --- Slow Endpoint ---
      if (pathname === '/slow') {
        const raw = Number(url.searchParams.get('ms') ?? 150);
        const ms = Number.isFinite(raw) ? Math.max(0, Math.min(MAX_SLOW_MS, Math.trunc(raw))) : 150;
        const timer = setTimeout(() => {
          timers.delete(timer);
          if (!res.writableEnded) {
            sendJson(res, 200, { delayedMs: ms });
          }
        }, ms);
        timers.add(timer);
        req.on('close', () => {
          if (timers.has(timer)) {
            clearTimeout(timer);
            timers.delete(timer);
          }
        });
        return;
      }

      // --- Forms, Force, Click Delay, DragTo, Touch, Custom Events ---
      if (pathname === '/form') {
        return sendHtml(
          res,
          200,
          `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Form Controls</title>
<style>
  body { margin: 20px; font-family: sans-serif; }
  .covered-wrap { position: relative; width: 220px; height: 40px; margin-bottom: 16px; }
  .covered-wrap input, .covered-wrap select { width: 200px; height: 32px; }
  .cover { position: absolute; inset: 0; background: rgba(0, 0, 0, 0.25); z-index: 10; }
  #drag-arena { display: flex; gap: 40px; margin-top: 20px; }
  #drag-source, #drag-target {
    width: 160px; height: 100px; user-select: none;
    display: flex; align-items: center; justify-content: center;
  }
  #drag-source { background: #3b82f6; color: #fff; }
  #drag-target { background: #10b981; color: #fff; }
</style>
</head>
<body>
  <section id="semantic">
    <label for="username">Username</label>
    <input id="username" type="text" placeholder="Enter username" />
    <label><input id="agree" type="checkbox" /> Accept terms</label>
    <button id="submit-btn" type="button">Submit</button>
    <ul id="items">
      <li class="item">Alpha</li>
      <li class="item" style="display:none">Hidden Item</li>
      <li class="item">Beta</li>
    </ul>
  </section>

  <section id="obscured">
    <div class="covered-wrap">
      <input id="covered-input" type="text" value="" />
      <div class="cover" id="input-cover"></div>
    </div>
    <div class="covered-wrap">
      <select id="covered-select">
        <option value="one">One</option>
        <option value="two">Two</option>
        <option value="three">Three</option>
      </select>
      <div class="cover" id="select-cover"></div>
    </div>
  </section>

  <section id="interactions">
    <button id="delay-btn" type="button">Hold Me</button>
    <button id="tap-btn" type="button">Tap Me</button>
    <div id="event-target">Event Target</div>
    <input id="type-input" type="text" />
    <div id="drag-arena">
      <div id="drag-source">Source</div>
      <div id="drag-target">Target</div>
    </div>
    <div id="drag-status">idle</div>
  </section>

  <script>
    window.__clickDelayMs = null;
    window.__downAt = 0;
    const delayBtn = document.getElementById('delay-btn');
    delayBtn.addEventListener('mousedown', () => { window.__downAt = performance.now(); });
    delayBtn.addEventListener('mouseup', () => { window.__clickDelayMs = performance.now() - window.__downAt; });

    window.__tapEvents = [];
    const tapBtn = document.getElementById('tap-btn');
    tapBtn.addEventListener('touchstart', () => window.__tapEvents.push('touchstart'));
    tapBtn.addEventListener('touchend', () => window.__tapEvents.push('touchend'));
    tapBtn.addEventListener('click', () => window.__tapEvents.push('click'));

    window.__customDetail = null;
    document.getElementById('event-target').addEventListener('conformance-ping', (e) => {
      window.__customDetail = e.detail;
    });

    window.__dragLog = { down: null, up: null, moved: false };
    const dragSrc = document.getElementById('drag-source');
    const dragDst = document.getElementById('drag-target');
    const dragStatus = document.getElementById('drag-status');
    let dragging = false;
    dragSrc.addEventListener('mousedown', (e) => {
      dragging = true;
      const r = dragSrc.getBoundingClientRect();
      window.__dragLog.down = { x: Math.round(e.clientX - r.left), y: Math.round(e.clientY - r.top) };
    });
    dragDst.addEventListener('mouseup', (e) => {
      if (!dragging) return;
      dragging = false;
      const r = dragDst.getBoundingClientRect();
      window.__dragLog.up = { x: Math.round(e.clientX - r.left), y: Math.round(e.clientY - r.top) };
      window.__dragLog.moved = true;
      dragStatus.textContent = 'dropped';
    });
  </script>
</body>
</html>`
        );
      }

      // --- Frames ---
      if (pathname === '/frames') {
        return sendHtml(
          res,
          200,
          `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Frames Host</title></head>
<body>
  <h1>Main Frame</h1>
  <div id="frame-host">
    <iframe name="child-frame" src="/frame-child" width="400" height="220"></iframe>
  </div>
</body>
</html>`
        );
      }

      if (pathname === '/frame-child') {
        return sendHtml(
          res,
          200,
          `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Child Frame</title></head>
<body>
  <h2 id="child-heading">Inside Child Frame</h2>
  <button id="child-btn" type="button" onclick="this.textContent='child-clicked'">Child Action</button>
  <iframe name="grandchild-frame" src="/frame-grandchild" width="320" height="120"></iframe>
</body>
</html>`
        );
      }

      if (pathname === '/frame-grandchild') {
        return sendHtml(
          res,
          200,
          `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Grandchild Frame</title></head>
<body>
  <p id="grandchild-text">Deep Leaf Frame</p>
</body>
</html>`
        );
      }

      // --- Popups ---
      if (pathname === '/popup-opener') {
        return sendHtml(
          res,
          200,
          `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Popup Opener</title></head>
<body>
  <h1>Popup Opener</h1>
  <a id="popup-link" href="/popup-target" target="_blank" rel="opener">Open Popup Link</a>
  <button id="popup-btn" type="button" onclick="window.open('/popup-target?via=js', '_blank')">Open Popup JS</button>
</body>
</html>`
        );
      }

      if (pathname === '/popup-target') {
        return sendHtml(
          res,
          200,
          `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Popup Target</title></head>
<body>
  <h1 id="popup-heading">Popup Arrived</h1>
  <div id="popup-cookie"></div>
  <script>document.getElementById('popup-cookie').textContent = document.cookie;</script>
</body>
</html>`
        );
      }

      // --- Dialogs ---
      if (pathname === '/dialogs') {
        return sendHtml(
          res,
          200,
          `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Dialogs</title></head>
<body>
  <button id="btn-alert" type="button" onclick="alert('hello-alert'); document.getElementById('out').textContent='alerted'">Alert</button>
  <button id="btn-confirm" type="button" onclick="document.getElementById('out').textContent='confirm:' + confirm('proceed?')">Confirm</button>
  <button id="btn-prompt" type="button" onclick="document.getElementById('out').textContent='prompt:' + String(prompt('enter name', 'default-val'))">Prompt</button>
  <div id="out">none</div>
</body>
</html>`
        );
      }

      // --- Downloads & Uploads ---
      if (pathname === '/download-page') {
        return sendHtml(
          res,
          200,
          `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Download Page</title></head>
<body>
  <a id="dl-link" href="/download/sample.txt" download="sample.txt">Download Sample</a>
</body>
</html>`
        );
      }

      if (pathname === '/download/sample.txt') {
        res.writeHead(200, {
          'content-type': 'text/plain; charset=utf-8',
          'content-disposition': 'attachment; filename="sample.txt"',
          'cache-control': 'no-store',
        });
        return res.end('hello-from-conformance-download\n');
      }

      if (pathname === '/upload-page') {
        return sendHtml(
          res,
          200,
          `<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Upload Page</title></head>
<body>
  <input id="file-input" type="file" />
  <button id="upload-btn" type="button">Upload</button>
  <pre id="upload-result"></pre>
  <script>
    document.getElementById('upload-btn').addEventListener('click', async () => {
      const f = document.getElementById('file-input').files[0];
      if (!f) return;
      const text = await f.text();
      const resp = await fetch('/upload', {
        method: 'POST',
        headers: { 'content-type': f.type || 'application/octet-stream', 'x-filename': f.name },
        body: text,
      });
      document.getElementById('upload-result').textContent = await resp.text();
    });
  </script>
</body>
</html>`
        );
      }

      if (pathname === '/upload' && req.method === 'POST') {
        const body = await readBody(req);
        return sendJson(res, 200, {
          filename: req.headers['x-filename'] || '',
          bytes: body.length,
          content: body.toString('utf8'),
        });
      }

      // --- Screenshot Pages ---
      if (pathname === '/screenshot-page') {
        const noBanner = url.searchParams.get('nobanner') === '1';
        return sendHtml(
          res,
          200,
          `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Screenshot Page</title>
<style>
  html, body { margin: 0; padding: 0; background: #ffffff; }
  #clip-box { position: absolute; left: 0; top: 0; width: 100px; height: 60px; background: #2563eb; }
  #outside-box { position: absolute; left: 160px; top: 0; width: 100px; height: 60px; background: #16a34a; }
  #hide-me { position: absolute; left: 0; top: 80px; width: 260px; height: 40px; background: #ef4444; }
</style>
</head>
<body>
  <div id="clip-box"></div>
  <div id="outside-box"></div>
  ${noBanner ? '' : '<div id="hide-me"></div>'}
</body>
</html>`
        );
      }

      if (pathname === '/screenshot-transparent') {
        return sendHtml(
          res,
          200,
          `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Transparent Screenshot</title>
<style>
  html, body { margin: 0; padding: 0; background: transparent; }
  #dot { position: absolute; left: 40px; top: 40px; width: 40px; height: 40px; background: #2563eb; }
</style>
</head>
<body>
  <div id="dot"></div>
</body>
</html>`
        );
      }

      if (pathname === '/screenshot-stabilize') {
        const settled = url.searchParams.get('settled') === '1';
        const rawDelay = Number(url.searchParams.get('delay') ?? 350);
        const delay = Number.isFinite(rawDelay) ? Math.max(0, Math.min(MAX_SLOW_MS, Math.trunc(rawDelay))) : 350;
        return sendHtml(
          res,
          200,
          `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Stabilize Screenshot</title>
<style>
  html, body { margin: 0; padding: 0; background: #ffffff; }
  #box { width: 120px; height: 80px; background: ${settled ? '#16a34a' : '#dc2626'}; }
</style>
</head>
<body>
  <div id="box"></div>
  ${
    settled
      ? ''
      : `<script>setTimeout(() => { document.getElementById('box').style.background = '#16a34a'; }, ${delay});</script>`
  }
</body>
</html>`
        );
      }

      // --- Status Codes ---
      if (pathname === '/status/404') {
        return sendHtml(res, 404, '<h1>Not Found</h1>');
      }
      if (pathname === '/status/500') {
        return sendHtml(res, 500, '<h1>Internal Error</h1>');
      }

      return sendHtml(res, 404, '<h1>Unknown Route</h1>');
    } catch (err) {
      const code = err && typeof err.statusCode === 'number' ? err.statusCode : 500;
      if (!res.writableEnded) {
        sendJson(res, code, { error: err?.message || 'Server error' });
      }
    }
  });

  server.on('connection', (socket) => {
    sockets.add(socket);
    socket.on('close', () => sockets.delete(socket));
  });

  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(port, host, () => {
      server.off('error', reject);
      resolve();
    });
  });

  const addr = server.address();
  const actualPort = typeof addr === 'object' && addr ? addr.port : port;
  const url = `http://${host}:${actualPort}`;

  return {
    server,
    port: actualPort,
    url,
    async close() {
      for (const timer of timers) clearTimeout(timer);
      timers.clear();
      for (const socket of sockets) socket.destroy();
      sockets.clear();
      await new Promise((resolve) => server.close(() => resolve()));
    },
  };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const port = Number(process.env.PORT || 0);
  const srv = await startServer({ port });
  console.log(`page-conformance server listening on ${srv.url}`);
  const shutdown = async () => {
    await srv.close();
    process.exit(0);
  };
  process.on('SIGINT', shutdown);
  process.on('SIGTERM', shutdown);
}
