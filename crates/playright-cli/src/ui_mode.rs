use std::collections::HashMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use playright_daemon::config::RuntimePaths;
use playright_protocol::EngineKind;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command as TokioCommand;
use tokio::sync::{oneshot, Mutex, Semaphore};

const MAX_UI_HEADER_BYTES: usize = 32 * 1024;
const MAX_UI_BODY_BYTES: usize = 256 * 1024;
const MAX_UI_OUTPUT_BYTES: usize = 256 * 1024;
const UI_CONN_LIMIT: usize = 64;
const UI_CSP: &str = "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'";

#[derive(Debug, Clone)]
pub struct UiModeOpts {
    pub host: String,
    pub port: u16,
    pub targets: Vec<String>,
    pub config: Option<String>,
    pub grep: Option<String>,
    pub grep_invert: Option<String>,
    pub project: Option<String>,
    pub engine_override: Option<EngineKind>,
    pub headed: bool,
    pub update_snapshots: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunRequestBody {
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    grep: Option<String>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    headed: Option<bool>,
    #[serde(default)]
    update_snapshots: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct UiRunSummary {
    run_id: u64,
    exit_code: i32,
    duration_ms: u64,
    target: Option<String>,
    grep: Option<String>,
    project: Option<String>,
    stats: Value,
    tests: Value,
    output: String,
    cancelled: bool,
}

struct UiState {
    running: bool,
    run_id: u64,
    active_target: Option<String>,
    last_run: Option<UiRunSummary>,
    cancel_tx: Option<oneshot::Sender<()>>,
    active_run_task: Option<tokio::task::JoinHandle<()>>,
}

struct UiServerCtx {
    paths: RuntimePaths,
    opts: UiModeOpts,
    cwd: PathBuf,
    exe_path: PathBuf,
    bound_host: String,
    bound_port: u16,
    state: Mutex<UiState>,
}

enum ReadReqOutcome {
    Eof,
    BadRequest(&'static str),
    PayloadTooLarge,
    Request {
        method: String,
        target: String,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    },
}

const UI_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>PlayRight — UI Mode</title>
<style>
  :root {
    --bg: #060911;
    --panel: #0b1120;
    --panel2: #0f172a;
    --border: #1e293b;
    --text: #f8fafc;
    --muted: #94a3b8;
    --emerald: #10b981;
    --blue: #3b82f6;
    --amber: #f59e0b;
    --red: #ef4444;
  }
  * { box-sizing: border-box; }
  body {
    margin: 0;
    background: var(--bg);
    color: var(--text);
    font-family: ui-sans-serif, -apple-system, BlinkMacSystemFont, "Segoe UI", Inter, sans-serif;
    min-height: 100vh;
    display: flex;
    flex-direction: column;
  }
  code, pre, .mono { font-family: ui-monospace, "SF Mono", Menlo, Consolas, monospace; }
  header {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 12px 18px;
    border-bottom: 1px solid var(--border);
    background: var(--panel);
  }
  .brand { display: flex; align-items: center; gap: 10px; font-weight: 800; font-size: 16px; }
  .dot { width: 9px; height: 9px; border-radius: 99px; background: var(--emerald); }
  .dot.running { background: var(--amber); box-shadow: 0 0 10px var(--amber); }
  .actions { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; }
  button, input {
    font: inherit;
    color: var(--text);
    background: var(--bg);
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 6px 11px;
    font-size: 13px;
  }
  button { cursor: pointer; background: var(--panel2); font-weight: 600; }
  button:hover:not(:disabled) { border-color: var(--emerald); }
  button:disabled { opacity: 0.45; cursor: not-allowed; }
  button.primary { background: #064e3b; border-color: var(--emerald); color: #ecfdf5; }
  button.danger { background: #450a0a; border-color: var(--red); color: #fecaca; }
  .layout {
    flex: 1;
    display: grid;
    grid-template-columns: 360px 1fr;
    min-height: 0;
  }
  @media (max-width: 900px) { .layout { grid-template-columns: 1fr; } }
  .sidebar {
    border-right: 1px solid var(--border);
    background: var(--panel);
    display: flex;
    flex-direction: column;
    min-height: 0;
  }
  .filter-bar { padding: 10px 12px; border-bottom: 1px solid var(--border); display: flex; gap: 8px; }
  .filter-bar input { flex: 1; min-width: 0; }
  .stats-bar {
    padding: 8px 12px;
    border-bottom: 1px solid var(--border);
    font-size: 12px;
    color: var(--muted);
    display: flex;
    gap: 10px;
    flex-wrap: wrap;
  }
  .test-list { flex: 1; overflow: auto; padding: 8px; }
  .file-group { margin-bottom: 10px; }
  .file-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 6px 8px;
    border-radius: 6px;
    background: var(--panel2);
    font-size: 12px;
    font-weight: 700;
    color: #cbd5e1;
  }
  .test-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 6px 8px 6px 14px;
    border-radius: 6px;
    font-size: 12.5px;
    cursor: pointer;
    margin-top: 2px;
  }
  .test-row:hover { background: rgba(59,130,246,0.12); }
  .test-row.selected { background: rgba(16,185,129,0.16); border: 1px solid rgba(16,185,129,0.35); }
  .test-title { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .badge {
    font-size: 10.5px;
    font-weight: 700;
    padding: 2px 6px;
    border-radius: 999px;
    text-transform: uppercase;
  }
  .st-passed { background: rgba(16,185,129,0.18); color: #34d399; }
  .st-failed { background: rgba(239,68,68,0.18); color: #f87171; }
  .st-skipped { background: rgba(148,163,184,0.18); color: #cbd5e1; }
  .st-running { background: rgba(245,158,11,0.18); color: #fbbf24; }
  .st-idle { background: rgba(30,41,59,0.7); color: #94a3b8; }
  .detail {
    padding: 18px 20px;
    overflow: auto;
    display: flex;
    flex-direction: column;
    gap: 14px;
  }
  .card {
    background: var(--panel);
    border: 1px solid var(--border);
    border-radius: 12px;
    padding: 14px 16px;
  }
  .card h3 { margin: 0 0 10px; font-size: 13px; text-transform: uppercase; letter-spacing: .05em; color: var(--emerald); }
  pre {
    margin: 0;
    padding: 10px 12px;
    border-radius: 8px;
    background: #04070d;
    border: 1px solid var(--border);
    color: #e2e8f0;
    font-size: 12px;
    white-space: pre-wrap;
    word-break: break-word;
    max-height: 360px;
    overflow: auto;
  }
  .err-box { border-color: rgba(239,68,68,0.45); color: #fecaca; }
  .meta { font-size: 12.5px; color: var(--muted); display: flex; flex-wrap: wrap; gap: 12px; }
  .mini-btn { padding: 2px 7px; font-size: 11px; }
</style>
</head>
<body>
<header>
  <div class="brand">
    <span class="dot" id="run-dot"></span>
    <span>Play<span style="color:var(--emerald)">Right</span></span>
    <span class="mono" style="font-size:12px;color:var(--muted);font-weight:500">UI Mode</span>
  </div>
  <div class="actions">
    <label style="display:flex;align-items:center;gap:5px;font-size:12.5px;color:var(--muted)">
      <input type="checkbox" id="opt-headed" /> Headed
    </label>
    <button class="primary" id="btn-run-all">Run All</button>
    <button class="danger" id="btn-stop" disabled>Stop</button>
    <button id="btn-reload">Reload Tests</button>
  </div>
</header>
<div class="layout">
  <aside class="sidebar">
    <div class="filter-bar">
      <input id="filter-input" placeholder="Filter tests by title or file..." />
    </div>
    <div class="stats-bar" id="stats-bar">Loading tests...</div>
    <div class="test-list" id="test-list"></div>
  </aside>
  <main class="detail">
    <div class="card" id="selected-card">
      <h3>Test Details</h3>
      <div class="meta" id="selected-meta">Select a test on the left or click Run All.</div>
      <div id="selected-body" style="margin-top:10px"></div>
    </div>
    <div class="card">
      <h3>Run Output &amp; Artifacts</h3>
      <div class="meta" id="artifacts-meta" style="margin-bottom:8px"></div>
      <pre id="run-output">No run executed yet.</pre>
    </div>
  </main>
</div>
<script>
const state = {
  tests: [],
  resultsByKey: new Map(),
  selectedKey: null,
  running: false,
  cwd: '',
  lastRun: null,
  htmlReportAvailable: false,
};

function relFile(file) {
  if (state.cwd && file.startsWith(state.cwd + '/')) {
    return file.slice(state.cwd.length + 1);
  }
  return file;
}

function testKey(t) {
  const title = Array.isArray(t.titlePath) ? t.titlePath.join(' › ') : (t.title || '');
  return (t.projectName || '') + '::' + relFile(t.file || '') + '::' + title;
}

async function fetchTests() {
  const res = await fetch('/api/tests');
  const data = await res.json();
  if (!res.ok) {
    document.getElementById('stats-bar').textContent = 'Error loading tests: ' + (data.error || res.status);
    return;
  }
  state.cwd = data.cwd || '';
  state.tests = Array.isArray(data.tests) ? data.tests : [];
  renderList();
}

async function fetchStatus() {
  const res = await fetch('/api/status');
  const data = await res.json();
  state.running = Boolean(data.running);
  state.htmlReportAvailable = Boolean(data.htmlReportAvailable);
  state.lastRun = data.lastRun || null;

  const dot = document.getElementById('run-dot');
  dot.className = state.running ? 'dot running' : 'dot';
  document.getElementById('btn-run-all').disabled = state.running;
  document.getElementById('btn-stop').disabled = !state.running;

  if (state.lastRun && Array.isArray(state.lastRun.tests)) {
    for (const r of state.lastRun.tests) {
      state.resultsByKey.set(testKey(r), r);
    }
  }

  const artMeta = document.getElementById('artifacts-meta');
  const parts = [];
  if (state.lastRun) {
    const st = state.lastRun.stats || {};
    parts.push('Last run #' + state.lastRun.runId + ' (' + (state.lastRun.durationMs || 0) + 'ms)');
    if (typeof st.passed === 'number') parts.push('passed: ' + st.passed);
    if (typeof st.failed === 'number') parts.push('failed: ' + st.failed);
    if (typeof st.skipped === 'number') parts.push('skipped: ' + st.skipped);
  }
  parts.push(state.htmlReportAvailable ? 'HTML report ready: run `playright show-report`' : 'Live watch: `playright watch`');
  artMeta.textContent = parts.join(' • ');

  document.getElementById('run-output').textContent =
    state.running
      ? 'Running tests...'
      : (state.lastRun && state.lastRun.output) ? state.lastRun.output : 'No run executed yet.';

  renderList();
  renderDetail();
}

async function triggerRun(payload) {
  const headed = document.getElementById('opt-headed').checked;
  const res = await fetch('/api/run', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ ...payload, headed }),
  });
  if (!res.ok) {
    const err = await res.json().catch(() => ({}));
    document.getElementById('run-output').textContent = 'Run error: ' + (err.error || res.status);
    return;
  }
  await fetchStatus();
}

async function stopRun() {
  await fetch('/api/stop', { method: 'POST' });
  await fetchStatus();
}

function renderList() {
  const filter = (document.getElementById('filter-input').value || '').trim().toLowerCase();
  const container = document.getElementById('test-list');
  container.textContent = '';

  const filtered = state.tests.filter((t) => {
    if (!filter) return true;
    const title = Array.isArray(t.titlePath) ? t.titlePath.join(' › ') : (t.title || '');
    return title.toLowerCase().includes(filter) || relFile(t.file || '').toLowerCase().includes(filter);
  });

  let passed = 0, failed = 0, skipped = 0;
  for (const t of filtered) {
    const r = state.resultsByKey.get(testKey(t));
    if (r?.status === 'passed') passed++;
    else if (r?.status === 'failed') failed++;
    else if (r?.status === 'skipped') skipped++;
  }
  document.getElementById('stats-bar').textContent =
    filtered.length + ' test(s)' + (passed + failed + skipped > 0 ? ` — ${passed} passed, ${failed} failed, ${skipped} skipped` : '');

  const byFile = new Map();
  for (const t of filtered) {
    const f = relFile(t.file || '');
    if (!byFile.has(f)) byFile.set(f, []);
    byFile.get(f).push(t);
  }

  for (const [file, items] of byFile.entries()) {
    const group = document.createElement('div');
    group.className = 'file-group';

    const head = document.createElement('div');
    head.className = 'file-head';
    const fname = document.createElement('span');
    fname.className = 'mono';
    fname.textContent = file;
    const runFileBtn = document.createElement('button');
    runFileBtn.className = 'mini-btn';
    runFileBtn.textContent = 'Run';
    runFileBtn.disabled = state.running;
    runFileBtn.addEventListener('click', () => triggerRun({ target: file }));
    head.appendChild(fname);
    head.appendChild(runFileBtn);
    group.appendChild(head);

    for (const t of items) {
      const k = testKey(t);
      const r = state.resultsByKey.get(k);
      const st = state.running ? 'running' : (r?.status || 'idle');
      const row = document.createElement('div');
      row.className = 'test-row' + (state.selectedKey === k ? ' selected' : '');
      row.addEventListener('click', () => {
        state.selectedKey = k;
        renderList();
        renderDetail();
      });

      const title = document.createElement('span');
      title.className = 'test-title';
      const label = Array.isArray(t.titlePath) ? t.titlePath.join(' › ') : (t.title || '');
      title.textContent = t.projectName ? `[${t.projectName}] ${label}` : label;

      const badge = document.createElement('span');
      badge.className = 'badge st-' + st;
      badge.textContent = st;

      const runOneBtn = document.createElement('button');
      runOneBtn.className = 'mini-btn';
      runOneBtn.textContent = '▶';
      runOneBtn.title = 'Run this test';
      runOneBtn.disabled = state.running;
      runOneBtn.addEventListener('click', (ev) => {
        ev.stopPropagation();
        state.selectedKey = k;
        const target = t.line ? `${file}:${t.line}` : file;
        triggerRun({ target, project: t.projectName || undefined });
      });

      row.appendChild(title);
      row.appendChild(badge);
      row.appendChild(runOneBtn);
      group.appendChild(row);
    }

    container.appendChild(group);
  }
}

function renderDetail() {
  const meta = document.getElementById('selected-meta');
  const body = document.getElementById('selected-body');
  body.textContent = '';

  const t = state.tests.find((item) => testKey(item) === state.selectedKey);
  if (!t) {
    meta.textContent = 'Select a test on the left or click Run All.';
    return;
  }
  const r = state.resultsByKey.get(state.selectedKey);
  const title = Array.isArray(t.titlePath) ? t.titlePath.join(' › ') : (t.title || '');
  const loc = `${relFile(t.file || '')}:${t.line || 1}`;
  meta.textContent = `${title} • ${loc}` + (r ? ` • ${r.status} (${r.durationMs || 0}ms)` : ' • not run yet');

  if (r && r.error) {
    const pre = document.createElement('pre');
    pre.className = 'err-box';
    pre.textContent = r.error;
    body.appendChild(pre);
  }
  if (r && Array.isArray(r.attachments) && r.attachments.length > 0) {
    const list = document.createElement('div');
    list.className = 'meta';
    list.style.marginTop = '8px';
    list.textContent = 'Attachments: ' + r.attachments.map((a) => `${a.name} (${a.path || a.contentType || ''})`).join(', ');
    body.appendChild(list);
  }
}

document.getElementById('btn-run-all').addEventListener('click', () => triggerRun({}));
document.getElementById('btn-stop').addEventListener('click', () => stopRun());
document.getElementById('btn-reload').addEventListener('click', () => fetchTests());
document.getElementById('filter-input').addEventListener('input', () => renderList());

fetchTests().then(fetchStatus);
setInterval(() => {
  if (state.running) fetchStatus();
}, 1000);
</script>
</body>
</html>
"##;

pub async fn run_ui_mode(paths: &RuntimePaths, opts: UiModeOpts) -> anyhow::Result<i32> {
    let cwd = std::env::current_dir()?;
    let exe_path = std::env::current_exe().context("failed to resolve current playright binary")?;

    let listener = TcpListener::bind((opts.host.as_str(), opts.port))
        .await
        .with_context(|| format!("failed to bind UI Mode server on {}:{}", opts.host, opts.port))?;
    let bound_port = listener.local_addr()?.port();
    let bind_url = format_host_url(&opts.host, bound_port);
    let open_url = browser_open_url(&opts.host, bound_port);

    if open_url != bind_url {
        println!("PlayRight UI Mode listening on {open_url} (bound to {bind_url}). Press Ctrl+C to quit.");
    } else {
        println!("PlayRight UI Mode listening on {bind_url}. Press Ctrl+C to quit.");
    }
    let _ = std::io::stdout().flush();

    let no_open = std::env::var("PLAYRIGHT_UI_NO_OPEN")
        .is_ok_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"));
    if !no_open && !is_headless_or_ci() {
        open_in_os_browser(&open_url);
    }

    let ctx = Arc::new(UiServerCtx {
        paths: paths.clone(),
        bound_host: opts.host.clone(),
        bound_port,
        opts,
        cwd,
        exe_path,
        state: Mutex::new(UiState {
            running: false,
            run_id: 0,
            active_target: None,
            last_run: None,
            cancel_tx: None,
            active_run_task: None,
        }),
    });

    let conn_sem = Arc::new(Semaphore::new(UI_CONN_LIMIT));
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                let active_handle = {
                    let mut st = ctx.state.lock().await;
                    if let Some(tx) = st.cancel_tx.take() {
                        let _ = tx.send(());
                    }
                    st.active_run_task.take()
                };
                if let Some(handle) = active_handle {
                    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
                }
                break;
            }
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let server_ctx = Arc::clone(&ctx);
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = tokio::time::timeout(
                        Duration::from_secs(60),
                        handle_http(stream, server_ctx),
                    )
                    .await;
                });
            }
        }
    }

    Ok(0)
}

async fn handle_http(mut stream: TcpStream, ctx: Arc<UiServerCtx>) -> anyhow::Result<()> {
    let (method, target, headers, body) = match read_http_request(&mut stream).await? {
        ReadReqOutcome::Eof => return Ok(()),
        ReadReqOutcome::BadRequest(msg) => {
            write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
            return Ok(());
        }
        ReadReqOutcome::PayloadTooLarge => {
            write_json_resp(
                &mut stream,
                "413 Payload Too Large",
                &json!({ "error": "request body too large" }),
            )
            .await?;
            return Ok(());
        }
        ReadReqOutcome::Request {
            method,
            target,
            headers,
            body,
        } => (method, target, headers, body),
    };

    let (path, _query) = target.split_once('?').unwrap_or((target.as_str(), ""));

    if method == "POST" && !is_allowed_post_origin(&headers, &ctx.bound_host, ctx.bound_port) {
        write_json_resp(
            &mut stream,
            "403 Forbidden",
            &json!({ "error": "cross-origin POST rejected" }),
        )
        .await?;
        return Ok(());
    }

    match (method.as_str(), path) {
        ("GET", "/") => {
            write_http_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                &[
                    ("Content-Security-Policy", UI_CSP),
                    ("Cache-Control", "no-store"),
                ],
                UI_HTML.as_bytes(),
            )
            .await?;
        }
        ("GET", "/api/health") => {
            write_json_resp(
                &mut stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "host": ctx.bound_host,
                    "port": ctx.bound_port,
                }),
            )
            .await?;
        }
        ("GET", "/api/tests") => match list_tests(&ctx).await {
            Ok(mut val) => {
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("cwd".to_string(), json!(ctx.cwd.to_string_lossy()));
                }
                write_json_resp(&mut stream, "200 OK", &val).await?;
            }
            Err(err) => {
                write_json_resp(
                    &mut stream,
                    "500 Internal Server Error",
                    &json!({ "error": err.to_string(), "tests": [], "total": 0 }),
                )
                .await?;
            }
        },
        ("GET", "/api/status") => {
            let st = ctx.state.lock().await;
            let report_index = ctx.cwd.join("playwright-report").join("index.html");
            let payload = json!({
                "running": st.running,
                "runId": st.run_id,
                "activeTarget": st.active_target,
                "lastRun": st.last_run,
                "htmlReportAvailable": report_index.is_file(),
                "htmlReportPath": report_index.to_string_lossy(),
                "cwd": ctx.cwd.to_string_lossy(),
            });
            drop(st);
            write_json_resp(&mut stream, "200 OK", &payload).await?;
        }
        ("POST", "/api/run") => {
            let req: RunRequestBody = if body.is_empty() {
                RunRequestBody::default()
            } else {
                match serde_json::from_slice(&body) {
                    Ok(v) => v,
                    Err(e) => {
                        write_json_resp(
                            &mut stream,
                            "400 Bad Request",
                            &json!({ "error": format!("invalid JSON body: {e}") }),
                        )
                        .await?;
                        return Ok(());
                    }
                }
            };

            if let Err(msg) = validate_run_request(&req) {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
                return Ok(());
            }

            let run_id = {
                let mut st = ctx.state.lock().await;
                if st.running {
                    drop(st);
                    write_json_resp(
                        &mut stream,
                        "409 Conflict",
                        &json!({ "error": "a test run is already in progress" }),
                    )
                    .await?;
                    return Ok(());
                }
                st.running = true;
                st.run_id += 1;
                let run_id = st.run_id;
                st.active_target = req.target.clone();
                let (tx, rx) = oneshot::channel();
                st.cancel_tx = Some(tx);
                let run_ctx = Arc::clone(&ctx);
                st.active_run_task = Some(tokio::spawn(async move {
                    execute_ui_run(run_ctx, run_id, req, rx).await;
                }));
                run_id
            };

            write_json_resp(
                &mut stream,
                "202 Accepted",
                &json!({ "started": true, "runId": run_id }),
            )
            .await?;
        }
        ("POST", "/api/stop") => {
            let stopped = {
                let mut st = ctx.state.lock().await;
                if let Some(tx) = st.cancel_tx.take() {
                    let _ = tx.send(());
                    true
                } else {
                    false
                }
            };
            write_json_resp(&mut stream, "200 OK", &json!({ "stopped": stopped })).await?;
        }
        _ => {
            write_json_resp(
                &mut stream,
                "404 Not Found",
                &json!({ "error": format!("not found: {method} {path}") }),
            )
            .await?;
        }
    }

    Ok(())
}

fn build_list_args(opts: &UiModeOpts) -> Vec<String> {
    let mut args = vec!["test".to_string(), "--list".to_string(), "--json".to_string()];
    if let Some(ref cfg) = opts.config {
        args.push("--config".to_string());
        args.push(cfg.clone());
    }
    if let Some(ref proj) = opts.project {
        args.push("--project".to_string());
        args.push(proj.clone());
    }
    if let Some(ref g) = opts.grep {
        args.push("--grep".to_string());
        args.push(g.clone());
    }
    if let Some(ref gi) = opts.grep_invert {
        args.push("--grep-invert".to_string());
        args.push(gi.clone());
    }
    args.extend(opts.targets.iter().cloned());
    args
}

fn build_run_args(opts: &UiModeOpts, req: &RunRequestBody) -> Vec<String> {
    let mut args = Vec::new();
    let headed = req.headed.unwrap_or(opts.headed);
    if headed {
        args.push("--headed".to_string());
    }
    if let Some(eng) = opts.engine_override {
        args.push("--engine".to_string());
        args.push(match eng {
            EngineKind::Chromium => "chromium".to_string(),
            EngineKind::WebKit => "webkit".to_string(),
            EngineKind::IosSafari => "ios-safari".to_string(),
        });
    }
    args.push("test".to_string());
    args.push("--json".to_string());
    if let Some(ref cfg) = opts.config {
        args.push("--config".to_string());
        args.push(cfg.clone());
    }
    let project = req
        .project
        .as_deref()
        .or(opts.project.as_deref())
        .filter(|p| !p.is_empty());
    if let Some(proj) = project {
        args.push(format!("--project={proj}"));
    }
    let grep = req
        .grep
        .as_deref()
        .or(opts.grep.as_deref())
        .filter(|g| !g.is_empty());
    if let Some(g) = grep {
        args.push(format!("--grep={g}"));
    }
    if let Some(ref gi) = opts.grep_invert {
        args.push("--grep-invert".to_string());
        args.push(gi.clone());
    }
    if req.update_snapshots.unwrap_or(opts.update_snapshots) {
        args.push("--update-snapshots".to_string());
    }
    if let Some(target) = req.target.as_deref().filter(|t| !t.is_empty()) {
        args.push("--".to_string());
        args.push(target.to_string());
    } else if !opts.targets.is_empty() {
        args.push("--".to_string());
        args.extend(opts.targets.iter().cloned());
    }
    args
}

async fn list_tests(ctx: &UiServerCtx) -> anyhow::Result<Value> {
    let args = build_list_args(&ctx.opts);
    let mut cmd = TokioCommand::new(&ctx.exe_path);
    cmd.args(&args)
        .current_dir(&ctx.cwd)
        .env("PLAYRIGHT_RUNTIME_DIR", &ctx.paths.runtime_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let output = cmd.output().await.context("failed to run `playright test --list --json`")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        anyhow::bail!(
            "test discovery failed (exit {:?}): {}",
            output.status.code(),
            stderr.trim()
        );
    }
    extract_json_object(&stdout)
        .ok_or_else(|| anyhow::anyhow!("invalid JSON from `test --list --json`: {}", stdout.trim()))
}

async fn execute_ui_run(
    ctx: Arc<UiServerCtx>,
    run_id: u64,
    req: RunRequestBody,
    cancel_rx: oneshot::Receiver<()>,
) {
    let started = Instant::now();
    let args = build_run_args(&ctx.opts, &req);
    let mut cmd = TokioCommand::new(&ctx.exe_path);
    cmd.args(&args)
        .current_dir(&ctx.cwd)
        .env("PLAYRIGHT_RUNTIME_DIR", &ctx.paths.runtime_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let spawn_res = cmd.spawn();
    let mut child = match spawn_res {
        Ok(c) => c,
        Err(err) => {
            let mut st = ctx.state.lock().await;
            st.running = false;
            st.active_target = None;
            st.cancel_tx = None;
            st.active_run_task = None;
            st.last_run = Some(UiRunSummary {
                run_id,
                exit_code: 1,
                duration_ms: started.elapsed().as_millis() as u64,
                target: req.target,
                grep: req.grep,
                project: req.project,
                stats: json!({}),
                tests: json!([]),
                output: format!("failed to spawn test runner: {err}"),
                cancelled: false,
            });
            return;
        }
    };

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut p) = stdout_pipe {
            let _ = p.read_to_end(&mut buf).await;
        }
        String::from_utf8_lossy(&buf).to_string()
    });
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut p) = stderr_pipe {
            let _ = p.read_to_end(&mut buf).await;
        }
        String::from_utf8_lossy(&buf).to_string()
    });

    let mut cancelled = false;
    let exit_code = tokio::select! {
        status = child.wait() => {
            status.ok().and_then(|s| s.code()).unwrap_or(1)
        }
        _ = cancel_rx => {
            cancelled = true;
            let _ = child.kill().await;
            let _ = child.wait().await;
            130
        }
    };

    let stdout = stdout_task.await.unwrap_or_default();
    let stderr = stderr_task.await.unwrap_or_default();
    let report = extract_json_report(&stdout);
    let stats = report
        .as_ref()
        .and_then(|r| r.get("stats").cloned())
        .unwrap_or_else(|| json!({}));
    let tests = report
        .as_ref()
        .and_then(|r| r.get("tests").cloned())
        .unwrap_or_else(|| json!([]));

    let mut combined_output = String::new();
    if !stderr.trim().is_empty() {
        combined_output.push_str(stderr.trim());
    }
    if report.is_none() && !stdout.trim().is_empty() {
        if !combined_output.is_empty() {
            combined_output.push('\n');
        }
        combined_output.push_str(stdout.trim());
    }
    if combined_output.is_empty() {
        combined_output = if cancelled {
            "Run cancelled.".to_string()
        } else if exit_code == 0 {
            "All tests passed.".to_string()
        } else {
            format!("Test run exited with code {exit_code}.")
        };
    }

    let combined_output = truncate_output(combined_output, MAX_UI_OUTPUT_BYTES);

    let mut st = ctx.state.lock().await;
    st.running = false;
    st.active_target = None;
    st.cancel_tx = None;
    st.active_run_task = None;
    st.last_run = Some(UiRunSummary {
        run_id,
        exit_code,
        duration_ms: started.elapsed().as_millis() as u64,
        target: req.target,
        grep: req.grep,
        project: req.project,
        stats,
        tests,
        output: combined_output,
        cancelled,
    });
}

fn extract_json_object(raw: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        return Some(v);
    }
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    if end < start {
        return None;
    }
    serde_json::from_str::<Value>(&raw[start..=end]).ok()
}

fn extract_json_report(raw: &str) -> Option<Value> {
    if let Some(start) = raw.find("{\n  \"stats\"") {
        if let Ok(v) = serde_json::from_str::<Value>(&raw[start..]) {
            return Some(v);
        }
    }
    extract_json_object(raw)
}

async fn read_http_request(stream: &mut TcpStream) -> anyhow::Result<ReadReqOutcome> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_double_crlf(&buf) {
            break pos;
        }
        if buf.len() >= MAX_UI_HEADER_BYTES {
            return Ok(ReadReqOutcome::BadRequest("headers too large"));
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(ReadReqOutcome::Eof);
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let head_str = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head_str.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let Some(method) = parts.next().map(ToString::to_string) else {
        return Ok(ReadReqOutcome::BadRequest("missing HTTP method"));
    };
    let Some(target) = parts.next().map(ToString::to_string) else {
        return Ok(ReadReqOutcome::BadRequest("missing HTTP target"));
    };

    let mut headers: HashMap<String, String> = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_len: usize = match headers.get("content-length") {
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) => n,
            Err(_) => return Ok(ReadReqOutcome::BadRequest("invalid content-length")),
        },
        None => 0,
    };
    if content_len > MAX_UI_BODY_BYTES {
        return Ok(ReadReqOutcome::PayloadTooLarge);
    }

    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_len {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
        if body.len() > MAX_UI_BODY_BYTES {
            return Ok(ReadReqOutcome::PayloadTooLarge);
        }
    }
    body.truncate(content_len);

    Ok(ReadReqOutcome::Request {
        method,
        target,
        headers,
        body,
    })
}

fn is_allowed_post_origin(
    headers: &HashMap<String, String>,
    bound_host: &str,
    bound_port: u16,
) -> bool {
    if let Some(sfs) = headers.get("sec-fetch-site") {
        let sfs_l = sfs.trim().to_ascii_lowercase();
        if sfs_l != "same-origin" && sfs_l != "none" {
            return false;
        }
    }
    if let Some(origin) = headers.get("origin") {
        let origin = origin.trim();
        let bound_origin = format_host_url(bound_host, bound_port);
        let allowed = origin == bound_origin
            || origin == format!("http://127.0.0.1:{bound_port}")
            || origin == format!("http://localhost:{bound_port}")
            || origin == format!("http://[::1]:{bound_port}");
        if !allowed {
            return false;
        }
    }
    true
}

fn truncate_output(mut s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    let mut cut = max_bytes;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    s.truncate(cut);
    s.push_str("\n... (output truncated)");
    s
}

fn validate_run_request(req: &RunRequestBody) -> Result<(), &'static str> {
    if let Some(target) = req.target.as_deref() {
        if target.starts_with('-') || target.contains('\0') {
            return Err("invalid target: must not start with '-' or contain NUL");
        }
    }
    if let Some(grep) = req.grep.as_deref() {
        if grep.contains('\0') {
            return Err("invalid grep: must not contain NUL");
        }
    }
    if let Some(project) = req.project.as_deref() {
        if project.starts_with('-') || project.contains('\0') {
            return Err("invalid project: must not start with '-' or contain NUL");
        }
    }
    Ok(())
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn write_http_resp(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> anyhow::Result<()> {
    let mut hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        hdr.push_str(&format!("{k}: {v}\r\n"));
    }
    hdr.push_str("\r\n");
    stream.write_all(hdr.as_bytes()).await?;
    stream.write_all(body).await?;
    Ok(())
}

async fn write_json_resp(stream: &mut TcpStream, status: &str, val: &Value) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec(val)?;
    write_http_resp(
        stream,
        status,
        "application/json; charset=utf-8",
        &[("Cache-Control", "no-store")],
        &bytes,
    )
    .await
}

fn format_host_url(host: &str, port: u16) -> String {
    let stripped = host.trim_start_matches('[').trim_end_matches(']');
    if stripped.contains(':') {
        format!("http://[{stripped}]:{port}")
    } else {
        format!("http://{stripped}:{port}")
    }
}

fn browser_open_url(host: &str, port: u16) -> String {
    let stripped = host.trim_start_matches('[').trim_end_matches(']');
    if stripped == "0.0.0.0" || stripped == "::" {
        format!("http://localhost:{port}")
    } else {
        format_host_url(host, port)
    }
}

fn is_headless_or_ci() -> bool {
    let ci = std::env::var("CI")
        .is_ok_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"));
    if ci {
        return true;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let has_display = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
            || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        if !has_display {
            return true;
        }
    }
    false
}

fn open_in_os_browser(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_url_formats_ipv4_and_ipv6() {
        assert_eq!(format_host_url("127.0.0.1", 9323), "http://127.0.0.1:9323");
        assert_eq!(format_host_url("::1", 9323), "http://[::1]:9323");
        assert_eq!(browser_open_url("0.0.0.0", 9323), "http://localhost:9323");
    }

    #[test]
    fn extract_json_report_handles_prefixed_stdout() {
        let raw = "some log line\n{\n  \"stats\": {\"passed\": 2},\n  \"tests\": []\n}\n";
        let parsed = extract_json_report(raw).expect("report parsed");
        assert_eq!(parsed["stats"]["passed"], 2);
    }

    #[test]
    fn build_list_and_run_args_forward_filters() {
        let opts = UiModeOpts {
            host: "127.0.0.1".to_string(),
            port: 0,
            targets: vec!["tests/a.spec.ts".to_string()],
            config: Some("playright.config.ts".to_string()),
            grep: Some("smoke".to_string()),
            grep_invert: Some("slow".to_string()),
            project: Some("chromium".to_string()),
            engine_override: Some(EngineKind::Chromium),
            headed: false,
            update_snapshots: false,
        };
        let list = build_list_args(&opts);
        assert!(list.contains(&"--list".to_string()));
        assert!(list.contains(&"--json".to_string()));
        assert!(list.contains(&"tests/a.spec.ts".to_string()));

        let req = RunRequestBody {
            target: Some("tests/a.spec.ts:10".to_string()),
            grep: None,
            project: None,
            headed: Some(true),
            update_snapshots: Some(true),
        };
        let run = build_run_args(&opts, &req);
        assert!(run.contains(&"--headed".to_string()));
        assert!(run.contains(&"--update-snapshots".to_string()));
        assert!(run.contains(&"--project=chromium".to_string()));
        assert!(run.contains(&"--grep=smoke".to_string()));
        assert!(run.contains(&"--".to_string()));
        assert!(run.contains(&"tests/a.spec.ts:10".to_string()));
        assert!(!run.contains(&"tests/a.spec.ts".to_string()));
    }

    #[test]
    fn post_origin_guard_blocks_cross_site_requests() {
        let empty = HashMap::new();
        assert!(is_allowed_post_origin(&empty, "127.0.0.1", 9323));

        let mut same = HashMap::new();
        same.insert("origin".to_string(), "http://127.0.0.1:9323".to_string());
        same.insert("sec-fetch-site".to_string(), "same-origin".to_string());
        assert!(is_allowed_post_origin(&same, "127.0.0.1", 9323));

        let mut localhost = HashMap::new();
        localhost.insert("origin".to_string(), "http://localhost:9323".to_string());
        assert!(is_allowed_post_origin(&localhost, "127.0.0.1", 9323));

        let mut evil = HashMap::new();
        evil.insert("origin".to_string(), "https://evil.example".to_string());
        assert!(!is_allowed_post_origin(&evil, "127.0.0.1", 9323));

        let mut wrong_port = HashMap::new();
        wrong_port.insert("origin".to_string(), "http://127.0.0.1:9999".to_string());
        assert!(!is_allowed_post_origin(&wrong_port, "127.0.0.1", 9323));

        let mut cross_site = HashMap::new();
        cross_site.insert("sec-fetch-site".to_string(), "cross-site".to_string());
        assert!(!is_allowed_post_origin(&cross_site, "127.0.0.1", 9323));
    }

    #[test]
    fn validate_run_request_rejects_flag_injection_and_nul() {
        let ok_req = RunRequestBody {
            target: Some("tests/a.spec.ts:10".to_string()),
            ..RunRequestBody::default()
        };
        assert!(validate_run_request(&ok_req).is_ok());

        let flag_req = RunRequestBody {
            target: Some("--config=/tmp/evil.ts".to_string()),
            ..RunRequestBody::default()
        };
        assert!(validate_run_request(&flag_req).is_err());

        let short_flag_req = RunRequestBody {
            target: Some("-x".to_string()),
            ..RunRequestBody::default()
        };
        assert!(validate_run_request(&short_flag_req).is_err());

        let nul_req = RunRequestBody {
            target: Some("tests/a.spec.ts\0".to_string()),
            ..RunRequestBody::default()
        };
        assert!(validate_run_request(&nul_req).is_err());

        let project_flag_req = RunRequestBody {
            project: Some("--headed".to_string()),
            ..RunRequestBody::default()
        };
        assert!(validate_run_request(&project_flag_req).is_err());
    }
}
