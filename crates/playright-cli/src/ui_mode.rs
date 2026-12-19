use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use playright_daemon::config::RuntimePaths;
use playright_daemon::top::Phase as TopPhase;
use playright_protocol::{Command, EngineKind, ResponsePayload};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command as TokioCommand;
use tokio::sync::{broadcast, oneshot, watch, Mutex, Semaphore};

use crate::client::send_command_no_retry;
use crate::impact::{
    self, impact_map_path_for, load_impact_map, ImportGraphCache,
};
use crate::test_runner::TestCmdOpts;
use crate::trace_viewer::redact_ai_prompt_secrets;
use crate::watch_test::{
    build_watch_skip_paths, candidate_specs_from_snapshot, count_last_failed, detect_file_delta,
    plan_watch_run, snapshot_mtimes_async, terminate_and_reap_child, FileDelta, WatchFilterMode,
    WatchRunPlan, DEBOUNCE_MS, POLL_INTERVAL_MS,
};

const MAX_UI_HEADER_BYTES: usize = 32 * 1024;
const MAX_UI_BODY_BYTES: usize = 256 * 1024;
const MAX_UI_OUTPUT_BYTES: usize = 256 * 1024;
const MAX_LIVE_STEPS: usize = 256;
const UI_CONN_LIMIT: usize = 64;
const UI_SSE_LIMIT: usize = 16;
const SSE_CHANNEL_CAPACITY: usize = 256;
const SSE_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const SSE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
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

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunRequestBody {
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    targets: Option<Vec<String>>,
    #[serde(default)]
    grep: Option<String>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    headed: Option<bool>,
    #[serde(default)]
    update_snapshots: Option<bool>,
    #[serde(default)]
    impacted: Option<bool>,
    #[serde(default)]
    last_failed: Option<bool>,
    #[serde(default)]
    cancel_in_flight: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WatchToggleBody {
    enabled: bool,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UiLiveStats {
    pub completed: usize,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UiLiveTestEvent {
    pub index: usize,
    pub project_name: String,
    pub file: String,
    pub line: u32,
    pub title: String,
    pub title_path: Vec<String>,
    pub status: String,
    pub retry: usize,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UiLiveStepEvent {
    pub seq: u64,
    pub elapsed_ms: u64,
    pub phase: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub detail: String,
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
    impacted: bool,
    stats: Value,
    tests: Value,
    steps: Vec<UiLiveStepEvent>,
    output: String,
    cancelled: bool,
}

#[derive(Debug, Clone)]
struct UiSseEvent {
    event: &'static str,
    data: Value,
}

struct UiState {
    running: bool,
    run_id: u64,
    active_pid: Option<u32>,
    active_target: Option<String>,
    active_impacted: bool,
    phase: Option<String>,
    live_stats: UiLiveStats,
    live_tests: Vec<UiLiveTestEvent>,
    live_steps: Vec<UiLiveStepEvent>,
    live_output: String,
    last_run: Option<UiRunSummary>,
    cancel_tx: Option<oneshot::Sender<()>>,
    active_run_task: Option<tokio::task::JoinHandle<()>>,
    watch_enabled: bool,
    watch_stop_tx: Option<oneshot::Sender<()>>,
    watch_task: Option<tokio::task::JoinHandle<()>>,
}

struct UiServerCtx {
    paths: RuntimePaths,
    opts: UiModeOpts,
    cwd: PathBuf,
    canon_cwd: PathBuf,
    exe_path: PathBuf,
    bound_host: String,
    bound_port: u16,
    state: Mutex<UiState>,
    events_tx: broadcast::Sender<UiSseEvent>,
    shutdown_rx: watch::Receiver<bool>,
    sse_sem: Arc<Semaphore>,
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
  button.accent { background: #1e3a8a; border-color: var(--blue); color: #dbeafe; }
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
    max-height: 340px;
    overflow: auto;
  }
  .steps-list {
    display: flex;
    flex-direction: column;
    gap: 4px;
    max-height: 220px;
    overflow: auto;
  }
  .step-row {
    font-size: 12px;
    padding: 5px 8px;
    border-radius: 6px;
    background: #04070d;
    border: 1px solid var(--border);
    color: #cbd5e1;
    display: flex;
    justify-content: space-between;
    gap: 10px;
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
    <span class="mono" id="phase-pill" style="font-size:11.5px;color:var(--amber)"></span>
  </div>
  <div class="actions">
    <label style="display:flex;align-items:center;gap:5px;font-size:12.5px;color:var(--muted)">
      <input type="checkbox" id="opt-headed" /> Headed
    </label>
    <label style="display:flex;align-items:center;gap:5px;font-size:12.5px;color:var(--muted)" title="Only run specs impacted by changed files">
      <input type="checkbox" id="opt-impacted" /> Impacted
    </label>
    <label style="display:flex;align-items:center;gap:5px;font-size:12.5px;color:var(--muted)" title="Auto-run impacted specs on file save">
      <input type="checkbox" id="opt-watch" /> Watch
    </label>
    <button class="primary" id="btn-run-all">Run All</button>
    <button class="accent" id="btn-run-impacted">Run Impacted</button>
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
      <h3>Live Steps &amp; Browser Activity</h3>
      <div class="meta" id="steps-meta" style="margin-bottom:8px">Waiting for active test steps…</div>
      <div class="steps-list mono" id="live-steps-list"></div>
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
  liveDoneKeys: new Set(),
  steps: [],
  selectedKey: null,
  running: false,
  activePid: null,
  activeTarget: null,
  phase: null,
  watchEnabled: false,
  cwd: '',
  canonCwd: '',
  liveOutput: '',
  liveStats: null,
  lastRun: null,
  htmlReportAvailable: false,
};

function relFile(file) {
  if (!file) return '';
  if (state.cwd && file.startsWith(state.cwd + '/')) {
    return file.slice(state.cwd.length + 1);
  }
  if (state.canonCwd && file.startsWith(state.canonCwd + '/')) {
    return file.slice(state.canonCwd.length + 1);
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
  state.canonCwd = data.canonCwd || state.cwd;
  state.tests = Array.isArray(data.tests) ? data.tests : [];
  renderList();
}

function applyStatusPayload(data) {
  state.running = Boolean(data.running);
  state.activePid = data.activePid || null;
  state.activeTarget = data.activeTarget || null;
  state.phase = data.phase || null;
  state.watchEnabled = Boolean(data.watchEnabled);
  state.htmlReportAvailable = Boolean(data.htmlReportAvailable);
  state.lastRun = data.lastRun || null;
  if (data.cwd) state.cwd = data.cwd;
  if (data.canonCwd) state.canonCwd = data.canonCwd;
  document.getElementById('opt-watch').checked = state.watchEnabled;

  if (state.running) {
    state.liveStats = data.liveStats || state.liveStats;
    if (typeof data.liveOutput === 'string') {
      state.liveOutput = data.liveOutput;
    }
    if (Array.isArray(data.liveSteps)) {
      state.steps = data.liveSteps;
    }
    if (Array.isArray(data.liveTests)) {
      for (const r of data.liveTests) {
        const k = testKey(r);
        state.liveDoneKeys.add(k);
        state.resultsByKey.set(k, r);
      }
    }
  } else {
    state.liveDoneKeys.clear();
    if (state.lastRun) {
      if (Array.isArray(state.lastRun.tests)) {
        for (const r of state.lastRun.tests) {
          state.resultsByKey.set(testKey(r), r);
        }
      }
      if (Array.isArray(state.lastRun.steps) && state.lastRun.steps.length > 0) {
        state.steps = state.lastRun.steps;
      }
    }
  }
  renderAll();
}

function renderAll() {
  const dot = document.getElementById('run-dot');
  dot.className = state.running ? 'dot running' : 'dot';
  document.getElementById('btn-run-all').disabled = state.running;
  document.getElementById('btn-run-impacted').disabled = state.running;
  const stopBtn = document.getElementById('btn-stop');
  stopBtn.disabled = !state.running;
  stopBtn.textContent = (state.running && state.activePid) ? ('Stop (PID ' + state.activePid + ')') : 'Stop';

  const phasePill = document.getElementById('phase-pill');
  phasePill.textContent = state.running
    ? ('[' + (state.phase || 'running') + ']')
    : (state.watchEnabled ? '[watching]' : '');

  const artMeta = document.getElementById('artifacts-meta');
  const parts = [];
  if (state.running && state.liveStats) {
    parts.push('Live run: ' + (state.liveStats.completed || 0) + ' completed');
    parts.push('passed: ' + (state.liveStats.passed || 0));
    parts.push('failed: ' + (state.liveStats.failed || 0));
    parts.push('skipped: ' + (state.liveStats.skipped || 0));
  } else if (state.lastRun) {
    const st = state.lastRun.stats || {};
    parts.push('Last run #' + state.lastRun.runId + ' (' + (state.lastRun.durationMs || 0) + 'ms)');
    if (state.lastRun.impacted) parts.push('impacted');
    if (typeof st.passed === 'number') parts.push('passed: ' + st.passed);
    if (typeof st.failed === 'number') parts.push('failed: ' + st.failed);
    if (typeof st.skipped === 'number') parts.push('skipped: ' + st.skipped);
  }
  parts.push(state.htmlReportAvailable ? 'HTML report ready: run `playright show-report`' : 'Live stream: connected');
  artMeta.textContent = parts.join(' • ');

  document.getElementById('run-output').textContent = state.running
    ? (state.liveOutput || 'Starting test runner…')
    : ((state.lastRun && state.lastRun.output) ? state.lastRun.output : 'No run executed yet.');

  renderSteps();
  renderList();
  renderDetail();
}

function renderSteps() {
  const meta = document.getElementById('steps-meta');
  const container = document.getElementById('live-steps-list');
  container.textContent = '';

  if (!state.steps || state.steps.length === 0) {
    meta.textContent = state.running ? 'Waiting for worker browser activity…' : 'No step telemetry captured yet.';
    return;
  }
  meta.textContent = state.steps.length + ' step event(s)';
  const recent = state.steps.slice(-40);
  for (const s of recent) {
    const row = document.createElement('div');
    row.className = 'step-row';
    const left = document.createElement('span');
    left.textContent = s.detail || ('[' + (s.phase || 'step') + '] ' + (s.url || ''));
    const right = document.createElement('span');
    right.style.color = 'var(--muted)';
    right.textContent = '+' + (s.elapsedMs || 0) + 'ms';
    row.appendChild(left);
    row.appendChild(right);
    container.appendChild(row);
  }
}

async function fetchStatus() {
  const res = await fetch('/api/status');
  const data = await res.json();
  applyStatusPayload(data);
}

async function triggerRun(payload) {
  const headed = document.getElementById('opt-headed').checked;
  const impactedToggle = document.getElementById('opt-impacted').checked;
  const impacted = typeof payload.impacted === 'boolean'
    ? payload.impacted
    : (impactedToggle && !payload.target);
  const res = await fetch('/api/run', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ ...payload, headed, impacted }),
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

async function toggleWatch(enabled) {
  const res = await fetch('/api/watch', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ enabled }),
  });
  if (res.ok) {
    const data = await res.json();
    state.watchEnabled = Boolean(data.watchEnabled);
    renderAll();
  }
}

function rowStatusFor(t, k) {
  const r = state.resultsByKey.get(k);
  if (state.running) {
    if (state.liveDoneKeys.has(k) && r && r.status) {
      return r.status;
    }
    if (state.activeTarget) {
      const f = relFile(t.file || '');
      const loc = t.line ? (f + ':' + t.line) : f;
      if (state.activeTarget !== f && state.activeTarget !== loc) {
        return r?.status || 'idle';
      }
    }
    return 'running';
  }
  return r?.status || 'idle';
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
    runFileBtn.addEventListener('click', () => triggerRun({ target: file, impacted: false }));
    head.appendChild(fname);
    head.appendChild(runFileBtn);
    group.appendChild(head);

    for (const t of items) {
      const k = testKey(t);
      const r = state.resultsByKey.get(k);
      const st = rowStatusFor(t, k);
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
      badge.textContent = (st !== 'running' && st !== 'idle' && r && typeof r.durationMs === 'number')
        ? `${st} ${r.durationMs}ms`
        : st;

      const runOneBtn = document.createElement('button');
      runOneBtn.className = 'mini-btn';
      runOneBtn.textContent = '▶';
      runOneBtn.title = 'Run this test';
      runOneBtn.disabled = state.running;
      runOneBtn.addEventListener('click', (ev) => {
        ev.stopPropagation();
        state.selectedKey = k;
        const target = t.line ? `${file}:${t.line}` : file;
        triggerRun({ target, project: t.projectName || undefined, impacted: false });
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

  const errMsg = r && (r.error || r.errorMessage);
  if (errMsg) {
    const pre = document.createElement('pre');
    pre.className = 'err-box';
    pre.textContent = errMsg;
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

function connectEventStream() {
  if (typeof EventSource === 'undefined') return;
  const es = new EventSource('/api/events');
  es.addEventListener('snapshot', (ev) => {
    try { applyStatusPayload(JSON.parse(ev.data)); } catch (_) {}
  });
  es.addEventListener('run_started', (ev) => {
    try {
      const d = JSON.parse(ev.data);
      state.running = true;
      state.activePid = d.pid || null;
      state.activeTarget = d.target || null;
      state.phase = 'setup';
      state.liveDoneKeys.clear();
      state.steps = [];
      state.liveOutput = '';
      state.liveStats = { completed: 0, passed: 0, failed: 0, skipped: 0, elapsedMs: 0 };
      renderAll();
    } catch (_) {}
  });
  es.addEventListener('test_result', (ev) => {
    try {
      const d = JSON.parse(ev.data);
      if (d.test) {
        const k = testKey(d.test);
        state.liveDoneKeys.add(k);
        state.resultsByKey.set(k, d.test);
      }
      if (d.liveStats) state.liveStats = d.liveStats;
      if (typeof d.line === 'string') {
        state.liveOutput = state.liveOutput ? (state.liveOutput + '\n' + d.line) : d.line;
      }
      renderAll();
    } catch (_) {}
  });
  es.addEventListener('step', (ev) => {
    try {
      const d = JSON.parse(ev.data);
      if (d.phase) state.phase = d.phase;
      if (d.step) {
        state.steps.push(d.step);
        if (state.steps.length > 256) state.steps.shift();
      }
      renderAll();
    } catch (_) {}
  });
  es.addEventListener('log_line', (ev) => {
    try {
      const d = JSON.parse(ev.data);
      if (typeof d.line === 'string') {
        state.liveOutput = state.liveOutput ? (state.liveOutput + '\n' + d.line) : d.line;
        document.getElementById('run-output').textContent = state.liveOutput;
      }
    } catch (_) {}
  });
  es.addEventListener('watch_triggered', (ev) => {
    try {
      const d = JSON.parse(ev.data);
      if (d.banner) {
        state.liveOutput = d.banner;
        renderAll();
      }
    } catch (_) {}
  });
  es.addEventListener('watch_mode', (ev) => {
    try {
      const d = JSON.parse(ev.data);
      state.watchEnabled = Boolean(d.watchEnabled);
      document.getElementById('opt-watch').checked = state.watchEnabled;
      renderAll();
    } catch (_) {}
  });
  es.addEventListener('run_finished', (ev) => {
    try {
      const d = JSON.parse(ev.data);
      state.running = false;
      state.activePid = null;
      state.phase = null;
      state.liveDoneKeys.clear();
      if (d.summary) {
        state.lastRun = d.summary;
        if (Array.isArray(d.summary.tests)) {
          for (const r of d.summary.tests) {
            state.resultsByKey.set(testKey(r), r);
          }
        }
        if (Array.isArray(d.summary.steps) && d.summary.steps.length > 0) {
          state.steps = d.summary.steps;
        }
      }
      if (typeof d.htmlReportAvailable === 'boolean') {
        state.htmlReportAvailable = d.htmlReportAvailable;
      }
      renderAll();
    } catch (_) {}
  });
}

document.getElementById('btn-run-all').addEventListener('click', () => triggerRun({}));
document.getElementById('btn-run-impacted').addEventListener('click', () => triggerRun({ impacted: true }));
document.getElementById('btn-stop').addEventListener('click', () => stopRun());
document.getElementById('btn-reload').addEventListener('click', () => fetchTests());
document.getElementById('opt-watch').addEventListener('change', (ev) => toggleWatch(ev.target.checked));
document.getElementById('filter-input').addEventListener('input', () => renderList());

fetchTests().then(fetchStatus).then(connectEventStream);
</script>
</body>
</html>
"##;

pub async fn run_ui_mode(paths: &RuntimePaths, opts: UiModeOpts) -> anyhow::Result<i32> {
    let cwd = std::env::current_dir()?;
    let canon_cwd = std::fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
    let exe_path =
        std::env::current_exe().context("failed to resolve current playright binary")?;

    let listener = TcpListener::bind((opts.host.as_str(), opts.port))
        .await
        .with_context(|| {
            format!(
                "failed to bind UI Mode server on {}:{}",
                opts.host, opts.port
            )
        })?;
    let bound_port = listener.local_addr()?.port();
    let bind_url = format_host_url(&opts.host, bound_port);
    let open_url = browser_open_url(&opts.host, bound_port);

    if open_url != bind_url {
        println!(
            "PlayRight UI Mode listening on {open_url} (bound to {bind_url}). Press Ctrl+C to quit."
        );
    } else {
        println!("PlayRight UI Mode listening on {bind_url}. Press Ctrl+C to quit.");
    }
    let _ = std::io::stdout().flush();

    let no_open = std::env::var("PLAYRIGHT_UI_NO_OPEN")
        .is_ok_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"));
    if !no_open && !crate::headful::is_headless_or_ci() {
        open_in_os_browser(&open_url);
    }

    let (events_tx, _) = broadcast::channel(SSE_CHANNEL_CAPACITY);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let ctx = Arc::new(UiServerCtx {
        paths: paths.clone(),
        bound_host: opts.host.clone(),
        bound_port,
        opts,
        cwd,
        canon_cwd,
        exe_path,
        state: Mutex::new(UiState {
            running: false,
            run_id: 0,
            active_pid: None,
            active_target: None,
            active_impacted: false,
            phase: None,
            live_stats: UiLiveStats::default(),
            live_tests: Vec::new(),
            live_steps: Vec::new(),
            live_output: String::new(),
            last_run: None,
            cancel_tx: None,
            active_run_task: None,
            watch_enabled: false,
            watch_stop_tx: None,
            watch_task: None,
        }),
        events_tx,
        shutdown_rx,
        sse_sem: Arc::new(Semaphore::new(UI_SSE_LIMIT)),
    });

    #[cfg(unix)]
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("failed to register SIGTERM handler")?;

    let conn_sem = Arc::new(Semaphore::new(UI_CONN_LIMIT));
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                let _ = shutdown_tx.send(true);
                shutdown_ui_tasks(&ctx).await;
                break;
            }
            _ = async {
                #[cfg(unix)]
                {
                    let _ = sigterm.recv().await;
                }
                #[cfg(not(unix))]
                {
                    std::future::pending::<()>().await;
                }
            } => {
                let _ = shutdown_tx.send(true);
                shutdown_ui_tasks(&ctx).await;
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
                    handle_http(stream, server_ctx, permit).await;
                });
            }
        }
    }

    Ok(0)
}

async fn shutdown_ui_tasks(ctx: &Arc<UiServerCtx>) {
    let (active_handle, watch_handle) = {
        let mut st = ctx.state.lock().await;
        if let Some(tx) = st.cancel_tx.take() {
            let _ = tx.send(());
        }
        if let Some(wtx) = st.watch_stop_tx.take() {
            let _ = wtx.send(());
        }
        st.watch_enabled = false;
        (st.active_run_task.take(), st.watch_task.take())
    };
    if let Some(wh) = watch_handle {
        let _ = tokio::time::timeout(Duration::from_secs(1), wh).await;
    }
    if let Some(handle) = active_handle {
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }
}

async fn build_status_snapshot(ctx: &UiServerCtx) -> Value {
    let st = ctx.state.lock().await;
    let report_index = ctx.cwd.join("playwright-report").join("index.html");
    json!({
        "running": st.running,
        "runId": st.run_id,
        "activePid": st.active_pid,
        "activeTarget": st.active_target,
        "impacted": st.active_impacted,
        "watchEnabled": st.watch_enabled,
        "phase": st.phase,
        "liveStats": st.live_stats,
        "liveTests": st.live_tests,
        "liveSteps": st.live_steps,
        "liveOutput": st.live_output,
        "lastRun": st.last_run,
        "htmlReportAvailable": report_index.is_file(),
        "htmlReportPath": report_index.to_string_lossy(),
        "cwd": ctx.cwd.to_string_lossy(),
        "canonCwd": ctx.canon_cwd.to_string_lossy(),
    })
}

async fn handle_http(
    mut stream: TcpStream,
    ctx: Arc<UiServerCtx>,
    http_permit: tokio::sync::OwnedSemaphorePermit,
) {
    let read_res = tokio::time::timeout(Duration::from_secs(15), read_http_request(&mut stream)).await;
    let (method, target, headers, body) = match read_res {
        Err(_) | Ok(Err(_)) | Ok(Ok(ReadReqOutcome::Eof)) => return,
        Ok(Ok(ReadReqOutcome::BadRequest(msg))) => {
            let _ = write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await;
            return;
        }
        Ok(Ok(ReadReqOutcome::PayloadTooLarge)) => {
            let _ = write_json_resp(
                &mut stream,
                "413 Payload Too Large",
                &json!({ "error": "request body too large" }),
            )
            .await;
            return;
        }
        Ok(Ok(ReadReqOutcome::Request {
            method,
            target,
            headers,
            body,
        })) => (method, target, headers, body),
    };

    let (path, _query) = target.split_once('?').unwrap_or((target.as_str(), ""));

    // SSE stream acquires a dedicated SSE permit and immediately releases the short-request HTTP permit
    // so open EventSource tabs can never starve `/api/stop`, `/api/run`, or `/api/status`.
    if method == "GET" && path == "/api/events" {
        drop(http_permit);
        let Ok(_sse_permit) = Arc::clone(&ctx.sse_sem).try_acquire_owned() else {
            let _ = write_json_resp(
                &mut stream,
                "503 Service Unavailable",
                &json!({ "error": "too many open event streams" }),
            )
            .await;
            return;
        };
        handle_sse_stream(stream, ctx).await;
        return;
    }

    let _ = tokio::time::timeout(
        Duration::from_secs(60),
        handle_short_http(&mut stream, &ctx, &method, path, &headers, &body),
    )
    .await;
}

async fn handle_short_http(
    stream: &mut TcpStream,
    ctx: &Arc<UiServerCtx>,
    method: &str,
    path: &str,
    headers: &HashMap<String, String>,
    body: &[u8],
) -> anyhow::Result<()> {
    if method == "POST" && !is_allowed_post_origin(headers, &ctx.bound_host, ctx.bound_port) {
        write_json_resp(
            stream,
            "403 Forbidden",
            &json!({ "error": "cross-origin POST rejected" }),
        )
        .await?;
        return Ok(());
    }

    match (method, path) {
        ("GET", "/") => {
            write_http_resp(
                stream,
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
                stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "host": ctx.bound_host,
                    "port": ctx.bound_port,
                }),
            )
            .await?;
        }
        ("GET", "/api/tests") => match list_tests(ctx).await {
            Ok(mut val) => {
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("cwd".to_string(), json!(ctx.cwd.to_string_lossy()));
                    obj.insert(
                        "canonCwd".to_string(),
                        json!(ctx.canon_cwd.to_string_lossy()),
                    );
                }
                write_json_resp(stream, "200 OK", &val).await?;
            }
            Err(err) => {
                write_json_resp(
                    stream,
                    "500 Internal Server Error",
                    &json!({ "error": err.to_string(), "tests": [], "total": 0 }),
                )
                .await?;
            }
        },
        ("GET", "/api/status") => {
            let payload = build_status_snapshot(ctx).await;
            write_json_resp(stream, "200 OK", &payload).await?;
        }
        ("POST", "/api/run") => {
            let req: RunRequestBody = if body.is_empty() {
                RunRequestBody::default()
            } else {
                match serde_json::from_slice(body) {
                    Ok(v) => v,
                    Err(e) => {
                        write_json_resp(
                            stream,
                            "400 Bad Request",
                            &json!({ "error": format!("invalid JSON body: {e}") }),
                        )
                        .await?;
                        return Ok(());
                    }
                }
            };

            if let Err(msg) = validate_run_request(&req) {
                write_json_resp(stream, "400 Bad Request", &json!({ "error": msg })).await?;
                return Ok(());
            }

            match start_ui_run(ctx, req, None).await {
                Ok(run_id) => {
                    write_json_resp(
                        stream,
                        "202 Accepted",
                        &json!({ "started": true, "runId": run_id }),
                    )
                    .await?;
                }
                Err(conflict_msg) => {
                    write_json_resp(
                        stream,
                        "409 Conflict",
                        &json!({ "error": conflict_msg }),
                    )
                    .await?;
                }
            }
        }
        ("POST", "/api/stop") => {
            let (stopped, pid) = cancel_active_ui_run(ctx).await;
            write_json_resp(
                stream,
                "200 OK",
                &json!({ "stopped": stopped, "pid": pid }),
            )
            .await?;
        }
        ("POST", "/api/watch") => {
            let req: WatchToggleBody = match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(e) => {
                    write_json_resp(
                        stream,
                        "400 Bad Request",
                        &json!({ "error": format!("invalid JSON body: {e}") }),
                    )
                    .await?;
                    return Ok(());
                }
            };
            set_ui_watch_mode(ctx, req.enabled).await;
            write_json_resp(
                stream,
                "200 OK",
                &json!({ "watchEnabled": req.enabled }),
            )
            .await?;
        }
        _ => {
            write_json_resp(
                stream,
                "404 Not Found",
                &json!({ "error": format!("not found: {method} {path}") }),
            )
            .await?;
        }
    }

    Ok(())
}

async fn write_sse_frame(stream: &mut TcpStream, event: &str, data: &Value) -> bool {
    let Ok(json_line) = serde_json::to_string(data) else {
        return false;
    };
    let frame = format!("event: {event}\ndata: {json_line}\n\n");
    matches!(
        tokio::time::timeout(SSE_WRITE_TIMEOUT, stream.write_all(frame.as_bytes())).await,
        Ok(Ok(()))
    )
}

async fn handle_sse_stream(mut stream: TcpStream, ctx: Arc<UiServerCtx>) {
    let _ = stream.set_nodelay(true);
    let headers = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: text/event-stream; charset=utf-8\r\n",
        "Cache-Control: no-cache, no-store\r\n",
        "Connection: keep-alive\r\n",
        "X-Accel-Buffering: no\r\n",
        "X-Content-Type-Options: nosniff\r\n",
        "Referrer-Policy: no-referrer\r\n\r\n",
    );
    if !matches!(
        tokio::time::timeout(SSE_WRITE_TIMEOUT, stream.write_all(headers.as_bytes())).await,
        Ok(Ok(()))
    ) {
        return;
    }

    let mut rx = ctx.events_tx.subscribe();
    let mut shutdown_rx = ctx.shutdown_rx.clone();

    let initial = build_status_snapshot(&ctx).await;
    if !write_sse_frame(&mut stream, "snapshot", &initial).await {
        return;
    }

    let mut heartbeat = tokio::time::interval(SSE_HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await;

    let mut eof_buf = [0u8; 64];
    loop {
        tokio::select! {
            // Instant disconnect detection: TCP FIN/RST from browser closes this task & drops `rx`.
            read_res = stream.read(&mut eof_buf) => {
                match read_res {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            _ = shutdown_rx.changed() => {
                break;
            }
            _ = heartbeat.tick() => {
                if !matches!(
                    tokio::time::timeout(SSE_WRITE_TIMEOUT, stream.write_all(b": keepalive\n\n")).await,
                    Ok(Ok(()))
                ) {
                    break;
                }
            }
            recv_res = rx.recv() => {
                match recv_res {
                    Ok(ev) => {
                        if !write_sse_frame(&mut stream, ev.event, &ev.data).await {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let resync = build_status_snapshot(&ctx).await;
                        if !write_sse_frame(&mut stream, "snapshot", &resync).await {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

async fn cancel_active_ui_run(ctx: &Arc<UiServerCtx>) -> (bool, Option<u32>) {
    let (stopped, pid, handle_opt) = {
        let mut st = ctx.state.lock().await;
        let pid = st.active_pid;
        if let Some(tx) = st.cancel_tx.take() {
            let _ = tx.send(());
            (true, pid, st.active_run_task.take())
        } else {
            (false, pid, None)
        }
    };
    if let Some(handle) = handle_opt {
        let _ = tokio::time::timeout(Duration::from_millis(600), handle).await;
    }
    (stopped, pid)
}

async fn start_ui_run(
    ctx: &Arc<UiServerCtx>,
    req: RunRequestBody,
    watch_banner: Option<String>,
) -> Result<u64, &'static str> {
    if req.cancel_in_flight.unwrap_or(false) {
        let _ = cancel_active_ui_run(ctx).await;
    }

    let mut st = ctx.state.lock().await;
    if st.running {
        return Err("a test run is already in progress");
    }
    st.running = true;
    st.run_id += 1;
    let run_id = st.run_id;
    st.active_pid = None;
    st.active_target = req
        .target
        .clone()
        .or_else(|| req.targets.as_ref().and_then(|v| v.first().cloned()));
    st.active_impacted = req.impacted.unwrap_or(false);
    st.phase = Some("setup".to_string());
    st.live_stats = UiLiveStats::default();
    st.live_tests.clear();
    st.live_steps.clear();
    st.live_output = watch_banner.unwrap_or_default();

    let (tx, rx) = oneshot::channel();
    st.cancel_tx = Some(tx);
    let run_ctx = Arc::clone(ctx);
    st.active_run_task = Some(tokio::spawn(async move {
        execute_ui_run(run_ctx, run_id, req, rx).await;
    }));
    Ok(run_id)
}

async fn set_ui_watch_mode(ctx: &Arc<UiServerCtx>, enabled: bool) {
    let prev_handle = {
        let mut st = ctx.state.lock().await;
        if st.watch_enabled == enabled {
            return;
        }
        st.watch_enabled = enabled;
        let stop_prev = if let Some(tx) = st.watch_stop_tx.take() {
            let _ = tx.send(());
            st.watch_task.take()
        } else {
            None
        };
        if enabled {
            let (wtx, wrx) = oneshot::channel();
            st.watch_stop_tx = Some(wtx);
            let watch_ctx = Arc::clone(ctx);
            st.watch_task = Some(tokio::spawn(async move {
                run_ui_file_watcher(watch_ctx, wrx).await;
            }));
        }
        stop_prev
    };
    if let Some(h) = prev_handle {
        let _ = tokio::time::timeout(Duration::from_millis(250), h).await;
    }
    let _ = ctx.events_tx.send(UiSseEvent {
        event: "watch_mode",
        data: json!({ "watchEnabled": enabled }),
    });
}

async fn run_ui_file_watcher(ctx: Arc<UiServerCtx>, mut stop_rx: oneshot::Receiver<()>) {
    let dummy_opts = TestCmdOpts {
        targets: ctx.opts.targets.clone(),
        config: ctx.opts.config.clone(),
        workers: None,
        grep: ctx.opts.grep.clone(),
        project: ctx.opts.project.clone(),
        reporter: None,
        json: false,
        update_snapshots: ctx.opts.update_snapshots,
        retries: None,
        repeat_each: None,
        forbid_only: false,
        engine_override: ctx.opts.engine_override,
        timeout_ms: None,
        output_dir: None,
        max_failures: None,
        global_timeout: None,
        grep_invert: ctx.opts.grep_invert.clone(),
        list: false,
        pass_with_no_tests: true,
        fail_on_flaky_tests: false,
        last_failed: false,
        only_changed: None,
        shard: None,
        debug: false,
        audit: None,
        quarantine: false,
        suppress_html_open: true,
        impacted: false,
        impact_base: None,
        impact_map: None,
        mock_mode: None,
        mock_dir: None,
        matrix: None,
    };

    let repo_root = impact::resolve_repo_root_once(&ctx.cwd);
    let extra_skip = build_watch_skip_paths(&ctx.cwd, &dummy_opts);
    let results_dir = ctx.cwd.join("test-results");
    let impact_map_path = impact_map_path_for(&ctx.cwd, None);
    let mut import_cache = ImportGraphCache::new();
    let mut prev = snapshot_mtimes_async(ctx.cwd.clone(), extra_skip.clone()).await;

    let mut accumulated = FileDelta::default();
    let mut debounce_deadline: Option<tokio::time::Instant> = None;
    let mut poll_interval = tokio::time::interval(Duration::from_millis(POLL_INTERVAL_MS));
    poll_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    poll_interval.tick().await;

    loop {
        tokio::select! {
            _ = &mut stop_rx => break,
            _ = async {
                match debounce_deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                debounce_deadline = None;
                let delta = std::mem::take(&mut accumulated);
                if delta.is_empty() {
                    continue;
                }
                let candidates = candidate_specs_from_snapshot(&ctx.cwd, &prev, &ctx.opts.targets);
                let impact_map = load_impact_map(&impact_map_path);
                let last_failed = count_last_failed(&results_dir);
                let plan = plan_watch_run(
                    &ctx.cwd,
                    &repo_root,
                    &ctx.opts.targets,
                    WatchFilterMode::Impacted,
                    &delta,
                    &candidates,
                    &impact_map,
                    &mut import_cache,
                    last_failed,
                );

                match plan {
                    WatchRunPlan::Skip { banner } => {
                        let _ = ctx.events_tx.send(UiSseEvent {
                            event: "watch_triggered",
                            data: json!({ "banner": banner, "skipped": true }),
                        });
                    }
                    WatchRunPlan::RunSpecs { targets, banner } => {
                        let _ = ctx.events_tx.send(UiSseEvent {
                            event: "watch_triggered",
                            data: json!({ "banner": banner, "targets": targets }),
                        });
                        let req = RunRequestBody {
                            targets: Some(targets),
                            impacted: Some(true),
                            cancel_in_flight: Some(true),
                            ..RunRequestBody::default()
                        };
                        let _ = start_ui_run(&ctx, req, Some(banner)).await;
                    }
                    WatchRunPlan::RunLastFailed { banner } => {
                        let _ = ctx.events_tx.send(UiSseEvent {
                            event: "watch_triggered",
                            data: json!({ "banner": banner, "lastFailed": true }),
                        });
                        let req = RunRequestBody {
                            last_failed: Some(true),
                            impacted: Some(true),
                            cancel_in_flight: Some(true),
                            ..RunRequestBody::default()
                        };
                        let _ = start_ui_run(&ctx, req, Some(banner)).await;
                    }
                    WatchRunPlan::RunAll { banner } => {
                        let _ = ctx.events_tx.send(UiSseEvent {
                            event: "watch_triggered",
                            data: json!({ "banner": banner, "fullSuite": true }),
                        });
                        let req = RunRequestBody {
                            impacted: Some(false),
                            cancel_in_flight: Some(true),
                            ..RunRequestBody::default()
                        };
                        let _ = start_ui_run(&ctx, req, Some(banner)).await;
                    }
                }
            }
            _ = poll_interval.tick() => {
                let curr = snapshot_mtimes_async(ctx.cwd.clone(), extra_skip.clone()).await;
                let step = detect_file_delta(&prev, &curr);
                if !step.is_empty() {
                    prev = curr;
                    accumulated.merge_from(step);
                    debounce_deadline = Some(
                        tokio::time::Instant::now() + Duration::from_millis(DEBOUNCE_MS),
                    );
                    let _ = cancel_active_ui_run(&ctx).await;
                }
            }
        }
    }
}

fn build_list_args(opts: &UiModeOpts) -> Vec<String> {
    let mut args = vec![
        "test".to_string(),
        "--list".to_string(),
        "--json".to_string(),
    ];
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
    // Stream live per-test completions on stderr via `list` while emitting full JSON on stdout!
    args.push("--reporter=list,json".to_string());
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
    if req.last_failed.unwrap_or(false) {
        args.push("--last-failed".to_string());
        args.push("--pass-with-no-tests".to_string());
    }
    let has_explicit_req_targets = req
        .target
        .as_deref()
        .is_some_and(|t| !t.is_empty())
        || req
            .targets
            .as_ref()
            .is_some_and(|v| !v.is_empty());
    if req.impacted.unwrap_or(false) && !has_explicit_req_targets && !req.last_failed.unwrap_or(false) {
        args.push("--impacted".to_string());
        args.push("--pass-with-no-tests".to_string());
    }
    if let Some(target) = req.target.as_deref().filter(|t| !t.is_empty()) {
        args.push("--".to_string());
        args.push(target.to_string());
    } else if let Some(targets) = req.targets.as_ref().filter(|v| !v.is_empty()) {
        args.push("--".to_string());
        args.extend(targets.iter().cloned());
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

    let output = cmd
        .output()
        .await
        .context("failed to run `playright test --list --json`")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        anyhow::bail!(
            "test discovery failed (exit {:?}): {}",
            output.status.code(),
            stderr.trim()
        );
    }
    extract_json_object(&stdout).ok_or_else(|| {
        anyhow::anyhow!(
            "invalid JSON from `test --list --json`: {}",
            stdout.trim()
        )
    })
}

fn phase_label(phase: TopPhase) -> &'static str {
    match phase {
        TopPhase::Setup => "setup",
        TopPhase::Waiting => "waiting",
        TopPhase::Running => "running",
        TopPhase::Teardown => "teardown",
    }
}

/// Strip ANSI CSI escape sequences so reporter output parses deterministically.
fn strip_ansi_codes(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn parse_short_duration_ms(raw: &str) -> Option<u64> {
    if let Some(ms) = raw.strip_suffix("ms") {
        return ms.parse::<u64>().ok();
    }
    if let Some(sec) = raw.strip_suffix('s') {
        let val: f64 = sec.parse().ok()?;
        if val.is_finite() && val >= 0.0 {
            return Some((val * 1000.0).round() as u64);
        }
        return None;
    }
    if let Some(min) = raw.strip_suffix('m') {
        let val: f64 = min.parse().ok()?;
        if val.is_finite() && val >= 0.0 {
            return Some((val * 60_000.0).round() as u64);
        }
        return None;
    }
    None
}

/// Parse a real-time `list` reporter line emitted by `playright test --reporter=list,json`:
/// `  ✓  1 [chromium] › tests/a.spec.ts:10 › suite › test title (retry #1) (42ms)`
pub fn parse_live_list_line(raw_line: &str) -> Option<UiLiveTestEvent> {
    let cleaned = strip_ansi_codes(raw_line);
    let after_lead = cleaned.strip_prefix("  ")?;
    let (status, after_sym) = if let Some(r) = after_lead.strip_prefix("✓  ") {
        ("passed", r)
    } else if let Some(r) = after_lead.strip_prefix("✘  ") {
        ("failed", r)
    } else if let Some(r) = after_lead.strip_prefix("-  ") {
        ("skipped", r)
    } else {
        return None;
    };

    let (idx_str, mut body) = after_sym.split_once(' ')?;
    let index: usize = idx_str.parse().ok()?;
    if index == 0 {
        return None;
    }

    let mut duration_ms = 0u64;
    if status != "skipped" {
        if let Some((before_dur, dur_part)) = body.rsplit_once(" (") {
            if let Some(dur_inner) = dur_part.strip_suffix(')') {
                if let Some(ms) = parse_short_duration_ms(dur_inner) {
                    duration_ms = ms;
                    body = before_dur;
                }
            }
        }
    }

    let mut retry = 0usize;
    if let Some((before_ret, ret_part)) = body.rsplit_once(" (retry #") {
        if let Some(num_str) = ret_part.strip_suffix(')') {
            if let Ok(r) = num_str.parse::<usize>() {
                retry = r;
                body = before_ret;
            }
        }
    }

    if let Some((before_rep, rep_part)) = body.rsplit_once(" (repeat #") {
        if let Some(num_str) = rep_part.strip_suffix(')') {
            if num_str.parse::<usize>().is_ok() {
                body = before_rep;
            }
        }
    }

    let parts: Vec<&str> = body.split(" › ").collect();
    let mut cursor = 0usize;
    let mut project_name = String::new();
    if let Some(first) = parts.first() {
        if first.starts_with('[') && first.ends_with(']') && first.len() >= 2 && parts.len() >= 2 {
            project_name = first[1..first.len() - 1].to_string();
            cursor = 1;
        }
    }

    if cursor >= parts.len() {
        return None;
    }

    let file_loc = parts[cursor];
    let (file, line) = if parts.len() > cursor + 1 {
        match file_loc.rsplit_once(':') {
            Some((f, l_str)) if !f.is_empty() => match l_str.parse::<u32>() {
                Ok(ln) => (f.to_string(), ln),
                Err(_) => (file_loc.to_string(), 0),
            },
            _ => (file_loc.to_string(), 0),
        }
    } else {
        // Whole-file failure entry (`<file>: <what>`) with no `›` segments
        let f = file_loc
            .split_once(": ")
            .map(|(f, _)| f)
            .unwrap_or(file_loc);
        return Some(UiLiveTestEvent {
            index,
            project_name,
            file: f.to_string(),
            line: 0,
            title: file_loc.to_string(),
            title_path: Vec::new(),
            status: status.to_string(),
            retry,
            duration_ms,
        });
    };

    let title_path: Vec<String> = parts[cursor + 1..]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let title = title_path.last().cloned().unwrap_or_default();

    Some(UiLiveTestEvent {
        index,
        project_name,
        file,
        line,
        title,
        title_path,
        status: status.to_string(),
        retry,
        duration_ms,
    })
}

async fn poll_live_daemon_steps(
    ctx: Arc<UiServerCtx>,
    run_id: u64,
    runner_pid: u32,
    started: Instant,
    mut stop_rx: oneshot::Receiver<()>,
) {
    let mut seq = 0u64;
    let mut last_phase: Option<String> = None;
    let mut last_session_stamp: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut tick = tokio::time::interval(Duration::from_millis(120));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = &mut stop_rx => break,
            _ = tick.tick() => {}
        }

        let Ok(Ok(snap)) =
            tokio::time::timeout(Duration::from_millis(150), playright_daemon::top::read(&ctx.paths)).await
        else {
            continue;
        };

        let Some(run) = snap.runs.get(&runner_pid) else {
            continue;
        };

        let phase = phase_label(run.phase).to_string();
        if last_phase.as_deref() != Some(phase.as_str()) {
            last_phase = Some(phase.clone());
            seq += 1;
            let step = UiLiveStepEvent {
                seq,
                elapsed_ms: started.elapsed().as_millis() as u64,
                phase: phase.clone(),
                worker_pid: None,
                session_id: None,
                engine: None,
                url: None,
                title: None,
                detail: format!(
                    "[{phase}] {} worker(s) active",
                    run.worker_pids.len()
                ),
            };
            record_and_broadcast_step(&ctx, run_id, &phase, step).await;
        }

        let active_sessions: Vec<(String, u32, EngineKind)> = snap
            .sessions
            .iter()
            .filter_map(|s| {
                let wp = s.worker_pid?;
                run.worker_pids
                    .contains(&wp)
                    .then(|| (s.id.clone(), wp, s.engine))
            })
            .collect();

        if active_sessions.is_empty() {
            continue;
        }

        let Ok(Ok(resp)) = tokio::time::timeout(
            Duration::from_millis(150),
            send_command_no_retry(&ctx.paths, "default", Command::ListSessions, false),
        )
        .await
        else {
            continue;
        };

        let Some(ResponsePayload::Sessions(summaries)) = resp.data else {
            continue;
        };
        let by_id: HashMap<&str, _> = summaries
            .iter()
            .map(|s| (s.session_id.as_str(), s))
            .collect();

        for (sid, wp, eng) in active_sessions {
            let Some(summary) = by_id.get(sid.as_str()) else {
                continue;
            };
            if summary.url.is_empty() || summary.url == "about:blank" {
                continue;
            }
            let safe_url = redact_ai_prompt_secrets(&summary.url);
            let safe_title = redact_ai_prompt_secrets(&summary.title);
            let stamp = (safe_url.clone(), safe_title.clone());
            if last_session_stamp.get(&sid) == Some(&stamp) {
                continue;
            }
            last_session_stamp.insert(sid.clone(), stamp);
            seq += 1;
            let eng_str = match eng {
                EngineKind::Chromium => "chromium",
                EngineKind::WebKit => "webkit",
                EngineKind::IosSafari => "ios-safari",
            }
            .to_string();
            let detail = if safe_title.is_empty() {
                format!("[{eng_str}] worker #{wp} -> {safe_url}")
            } else {
                format!("[{eng_str}] worker #{wp} -> {safe_url} ({safe_title})")
            };
            let step = UiLiveStepEvent {
                seq,
                elapsed_ms: started.elapsed().as_millis() as u64,
                phase: phase.clone(),
                worker_pid: Some(wp),
                session_id: Some(sid),
                engine: Some(eng_str),
                url: Some(safe_url),
                title: (!safe_title.is_empty()).then_some(safe_title),
                detail,
            };
            record_and_broadcast_step(&ctx, run_id, &phase, step).await;
        }
    }
}

async fn record_and_broadcast_step(
    ctx: &UiServerCtx,
    run_id: u64,
    phase: &str,
    step: UiLiveStepEvent,
) {
    {
        let mut st = ctx.state.lock().await;
        if !st.running || st.run_id != run_id {
            return;
        }
        st.phase = Some(phase.to_string());
        if st.live_steps.len() >= MAX_LIVE_STEPS {
            st.live_steps.remove(0);
        }
        st.live_steps.push(step.clone());
    }
    let _ = ctx.events_tx.send(UiSseEvent {
        event: "step",
        data: json!({
            "runId": run_id,
            "phase": phase,
            "step": step,
        }),
    });
}

async fn execute_ui_run(
    ctx: Arc<UiServerCtx>,
    run_id: u64,
    req: RunRequestBody,
    cancel_rx: oneshot::Receiver<()>,
) {
    let started = Instant::now();
    let impacted = req.impacted.unwrap_or(false);
    let args = build_run_args(&ctx.opts, &req);
    let mut cmd = TokioCommand::new(&ctx.exe_path);
    cmd.args(&args)
        .current_dir(&ctx.cwd)
        .env("PLAYRIGHT_RUNTIME_DIR", &ctx.paths.runtime_dir)
        .env("PLAYWRIGHT_HTML_OPEN", "never")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            let summary = UiRunSummary {
                run_id,
                exit_code: 1,
                duration_ms: started.elapsed().as_millis() as u64,
                target: req.target,
                grep: req.grep,
                project: req.project,
                impacted,
                stats: json!({}),
                tests: json!([]),
                steps: Vec::new(),
                output: format!("failed to spawn test runner: {err}"),
                cancelled: false,
            };
            let mut st = ctx.state.lock().await;
            st.running = false;
            st.active_pid = None;
            st.active_target = None;
            st.phase = None;
            st.cancel_tx = None;
            st.active_run_task = None;
            st.last_run = Some(summary.clone());
            drop(st);
            let _ = ctx.events_tx.send(UiSseEvent {
                event: "run_finished",
                data: json!({ "summary": summary, "htmlReportAvailable": false }),
            });
            return;
        }
    };

    let child_pid = child.id();
    {
        let mut st = ctx.state.lock().await;
        st.active_pid = child_pid;
    }
    let _ = ctx.events_tx.send(UiSseEvent {
        event: "run_started",
        data: json!({
            "runId": run_id,
            "pid": child_pid,
            "target": req.target,
            "targets": req.targets,
            "impacted": impacted,
        }),
    });

    let (step_stop_tx, step_stop_rx) = oneshot::channel::<()>();
    let step_task = child_pid.map(|pid| {
        tokio::spawn(poll_live_daemon_steps(
            Arc::clone(&ctx),
            run_id,
            pid,
            started,
            step_stop_rx,
        ))
    });

    let mut stdout_pipe = child.stdout.take();
    let stdout_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut p) = stdout_pipe {
            let _ = p.read_to_end(&mut buf).await;
        }
        String::from_utf8_lossy(&buf).to_string()
    });

    let stderr_pipe = child.stderr.take();
    let stderr_ctx = Arc::clone(&ctx);
    let stderr_task = tokio::spawn(async move {
        let mut full_stderr = String::new();
        let Some(pipe) = stderr_pipe else {
            return full_stderr;
        };
        let mut lines = BufReader::new(pipe).lines();
        while let Ok(Some(raw_line)) = lines.next_line().await {
            let safe_line = redact_ai_prompt_secrets(&raw_line);
            if !full_stderr.is_empty() {
                full_stderr.push('\n');
            }
            full_stderr.push_str(&safe_line);

            if let Some(live_ev) = parse_live_list_line(&safe_line) {
                let stats_snap = {
                    let mut st = stderr_ctx.state.lock().await;
                    if st.running && st.run_id == run_id {
                        st.live_stats.completed += 1;
                        match live_ev.status.as_str() {
                            "passed" => st.live_stats.passed += 1,
                            "failed" => st.live_stats.failed += 1,
                            "skipped" => st.live_stats.skipped += 1,
                            _ => {}
                        }
                        st.live_stats.elapsed_ms = started.elapsed().as_millis() as u64;
                        st.live_tests.push(live_ev.clone());
                        if !st.live_output.is_empty() {
                            st.live_output.push('\n');
                        }
                        st.live_output.push_str(&safe_line);
                        st.live_output =
                            truncate_output(std::mem::take(&mut st.live_output), MAX_UI_OUTPUT_BYTES);
                    }
                    st.live_stats.clone()
                };
                let _ = stderr_ctx.events_tx.send(UiSseEvent {
                    event: "test_result",
                    data: json!({
                        "runId": run_id,
                        "test": live_ev,
                        "liveStats": stats_snap,
                        "line": safe_line,
                    }),
                });
            } else if !safe_line.trim().is_empty() {
                {
                    let mut st = stderr_ctx.state.lock().await;
                    if st.running && st.run_id == run_id {
                        if !st.live_output.is_empty() {
                            st.live_output.push('\n');
                        }
                        st.live_output.push_str(&safe_line);
                        st.live_output =
                            truncate_output(std::mem::take(&mut st.live_output), MAX_UI_OUTPUT_BYTES);
                    }
                }
                let _ = stderr_ctx.events_tx.send(UiSseEvent {
                    event: "log_line",
                    data: json!({
                        "runId": run_id,
                        "line": safe_line,
                    }),
                });
            }
        }
        full_stderr
    });

    let mut cancelled = false;
    let exit_code = tokio::select! {
        status = child.wait() => {
            status.ok().and_then(|s| s.code()).unwrap_or(1)
        }
        _ = cancel_rx => {
            cancelled = true;
            terminate_and_reap_child(&mut child, 150).await;
            130
        }
    };

    let _ = step_stop_tx.send(());
    if let Some(st_handle) = step_task {
        let _ = tokio::time::timeout(Duration::from_millis(200), st_handle).await;
    }

    let drain_timeout = if cancelled {
        Duration::from_millis(150)
    } else {
        Duration::from_secs(2)
    };
    let stdout = drain_output_task(stdout_task, drain_timeout).await;
    let stderr = drain_output_task(stderr_task, drain_timeout).await;
    let report = extract_json_report(&stdout);

    let (fallback_stats, fallback_tests, captured_steps) = {
        let st = ctx.state.lock().await;
        (
            json!({
                "passed": st.live_stats.passed,
                "failed": st.live_stats.failed,
                "skipped": st.live_stats.skipped,
            }),
            serde_json::to_value(&st.live_tests).unwrap_or_else(|_| json!([])),
            st.live_steps.clone(),
        )
    };

    let stats = report
        .as_ref()
        .and_then(|r| r.get("stats").cloned())
        .unwrap_or(fallback_stats);
    let tests = report
        .as_ref()
        .and_then(|r| r.get("tests").cloned())
        .unwrap_or(fallback_tests);

    let mut combined_output = String::new();
    if !stderr.trim().is_empty() {
        combined_output.push_str(stderr.trim());
    }
    if report.is_none() && !stdout.trim().is_empty() {
        let safe_stdout = redact_ai_prompt_secrets(stdout.trim());
        if !combined_output.is_empty() {
            combined_output.push('\n');
        }
        combined_output.push_str(&safe_stdout);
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
    let summary = UiRunSummary {
        run_id,
        exit_code,
        duration_ms: started.elapsed().as_millis() as u64,
        target: req.target,
        grep: req.grep,
        project: req.project,
        impacted,
        stats,
        tests,
        steps: captured_steps,
        output: combined_output,
        cancelled,
    };

    let html_ready = ctx.cwd.join("playwright-report").join("index.html").is_file();
    {
        let mut st = ctx.state.lock().await;
        st.running = false;
        st.active_pid = None;
        st.active_target = None;
        st.phase = None;
        st.cancel_tx = None;
        st.active_run_task = None;
        st.last_run = Some(summary.clone());
    }

    let _ = ctx.events_tx.send(UiSseEvent {
        event: "run_finished",
        data: json!({
            "summary": summary,
            "htmlReportAvailable": html_ready,
        }),
    });
}

async fn drain_output_task(
    mut handle: tokio::task::JoinHandle<String>,
    timeout: Duration,
) -> String {
    match tokio::time::timeout(timeout, &mut handle).await {
        Ok(Ok(s)) => s,
        Ok(Err(_)) => String::new(),
        Err(_) => {
            handle.abort();
            let _ = handle.await;
            String::new()
        }
    }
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
    if let Some(ref targets) = req.targets {
        if targets.len() > 1024 {
            return Err("invalid targets: exceeds 1024 entries");
        }
        for t in targets {
            if t.starts_with('-') || t.contains('\0') {
                return Err("invalid targets entry: must not start with '-' or contain NUL");
            }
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
    fn build_list_and_run_args_forward_filters_and_impacted_toggle() {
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
            headed: Some(true),
            update_snapshots: Some(true),
            ..RunRequestBody::default()
        };
        let run = build_run_args(&opts, &req);
        assert!(run.contains(&"--reporter=list,json".to_string()));
        assert!(run.contains(&"--headed".to_string()));
        assert!(run.contains(&"--update-snapshots".to_string()));
        assert!(run.contains(&"--project=chromium".to_string()));
        assert!(run.contains(&"--grep=smoke".to_string()));
        assert!(run.contains(&"--".to_string()));
        assert!(run.contains(&"tests/a.spec.ts:10".to_string()));
        assert!(!run.contains(&"tests/a.spec.ts".to_string()));

        // 1-click "Run Impacted" without single-file target override adds `--impacted`
        let impacted_req = RunRequestBody {
            impacted: Some(true),
            ..RunRequestBody::default()
        };
        let impacted_args = build_run_args(&opts, &impacted_req);
        assert!(impacted_args.contains(&"--impacted".to_string()));
        assert!(impacted_args.contains(&"--pass-with-no-tests".to_string()));
    }

    #[test]
    fn parse_live_list_line_extracts_test_progress_and_preserves_xss_strings_as_data() {
        let passed = parse_live_list_line(
            "  ✓  1 [chromium] › tests/checkout.spec.ts:42 › Checkout › submits order (128ms)",
        )
        .expect("parse passed line");
        assert_eq!(passed.index, 1);
        assert_eq!(passed.project_name, "chromium");
        assert_eq!(passed.file, "tests/checkout.spec.ts");
        assert_eq!(passed.line, 42);
        assert_eq!(
            passed.title_path,
            vec!["Checkout".to_string(), "submits order".to_string()]
        );
        assert_eq!(passed.title, "submits order");
        assert_eq!(passed.status, "passed");
        assert_eq!(passed.retry, 0);
        assert_eq!(passed.duration_ms, 128);

        let retried_xss = parse_live_list_line(
            "  ✘  2 tests/xss.spec.ts:7 › <img src=x onerror=alert(1)> (retry #2) (1.5s)",
        )
        .expect("parse failed line with retry and HTML chars");
        assert_eq!(retried_xss.index, 2);
        assert_eq!(retried_xss.project_name, "");
        assert_eq!(retried_xss.file, "tests/xss.spec.ts");
        assert_eq!(retried_xss.line, 7);
        assert_eq!(retried_xss.title, "<img src=x onerror=alert(1)>");
        assert_eq!(retried_xss.status, "failed");
        assert_eq!(retried_xss.retry, 2);
        assert_eq!(retried_xss.duration_ms, 1500);

        let skipped = parse_live_list_line("  -  3 [webkit] › tests/skip.spec.ts:12 › skipped case")
            .expect("parse skipped line");
        assert_eq!(skipped.status, "skipped");
        assert_eq!(skipped.duration_ms, 0);
        assert_eq!(skipped.project_name, "webkit");

        // Must never misparse summary lines or impact banner bullets:
        assert!(parse_live_list_line("  - tests/checkout.spec.ts: imports auth.ts").is_none());
        assert!(parse_live_list_line("  2 passed (85ms)").is_none());
        assert!(parse_live_list_line("Impacted selection: 1/3 specs selected").is_none());
    }

    #[test]
    fn embedded_ui_html_enforces_zero_inner_html_contract() {
        assert!(!UI_HTML.contains("innerHTML"));
        assert!(!UI_HTML.contains("outerHTML"));
        assert!(!UI_HTML.contains("insertAdjacentHTML"));
        assert!(!UI_HTML.contains("document.write"));
    }

    #[tokio::test]
    async fn drain_output_task_aborts_stuck_pipe_task_after_timeout() {
        let stuck = tokio::spawn(async move {
            std::future::pending::<()>().await;
            "never".to_string()
        });
        let started = Instant::now();
        let out = drain_output_task(stuck, Duration::from_millis(50)).await;
        assert_eq!(out, "");
        assert!(started.elapsed() < Duration::from_secs(1));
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

        let bad_targets_req = RunRequestBody {
            targets: Some(vec!["--evil".to_string()]),
            ..RunRequestBody::default()
        };
        assert!(validate_run_request(&bad_targets_req).is_err());
    }
}
