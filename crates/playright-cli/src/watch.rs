use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use playright_daemon::config::RuntimePaths;
use playright_protocol::{
    parse_batch_step, validate_session_id, ClickOpts, Command, EngineKind, FillOpts, MouseButton,
    OpenOpts, PressOpts, ResponsePayload, ResponseStatus, SnapOpts,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::client::send_command;

const MAX_WATCH_BODY_BYTES: usize = 2 * 1024 * 1024;
const WATCH_CONN_LIMIT: usize = 64;
const WATCH_CSP: &str = "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'";

const WATCH_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>PlayRight — Mission Control</title>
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
    --violet: #8b5cf6;
    --amber: #f59e0b;
    --red: #ef4444;
  }
  * { box-sizing: border-box; }
  body {
    margin: 0;
    background: radial-gradient(circle at 12% 0%, rgba(16,185,129,0.12), transparent 40%),
                radial-gradient(circle at 88% 0%, rgba(59,130,246,0.12), transparent 40%),
                var(--bg);
    color: var(--text);
    font-family: ui-sans-serif, -apple-system, BlinkMacSystemFont, "Segoe UI", Inter, sans-serif;
    min-height: 100vh;
  }
  code, pre, .mono {
    font-family: ui-monospace, "SF Mono", Menlo, Consolas, monospace;
  }
  header {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 14px 22px;
    border-bottom: 1px solid var(--border);
    background: rgba(11, 17, 32, 0.92);
    backdrop-filter: blur(8px);
    position: sticky;
    top: 0;
    z-index: 20;
  }
  .brand { display: flex; align-items: center; gap: 10px; font-weight: 800; font-size: 18px; }
  .dot { width: 9px; height: 9px; border-radius: 99px; background: var(--emerald); box-shadow: 0 0 10px var(--emerald); }
  .pills { display: flex; flex-wrap: wrap; gap: 8px; align-items: center; }
  .pill {
    font-size: 12px;
    padding: 5px 10px;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: var(--panel2);
    color: var(--muted);
  }
  .pill strong { color: var(--text); }
  main { padding: 20px 22px 48px; max-width: 1480px; margin: 0 auto; }
  .toolbar {
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
    align-items: center;
    margin-bottom: 18px;
    background: var(--panel);
    border: 1px solid var(--border);
    border-radius: 12px;
    padding: 12px 14px;
  }
  input, select, button {
    font: inherit;
    color: var(--text);
    background: var(--bg);
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 7px 11px;
    font-size: 13px;
  }
  button { cursor: pointer; background: var(--panel2); font-weight: 600; transition: border-color .15s; }
  button:hover { border-color: var(--emerald); }
  button.primary { background: #064e3b; border-color: var(--emerald); color: #ecfdf5; }
  button.danger { background: #450a0a; border-color: var(--red); color: #fecaca; }
  .grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(330px, 1fr));
    gap: 16px;
  }
  .card {
    background: var(--panel);
    border: 1px solid var(--border);
    border-radius: 14px;
    overflow: hidden;
    display: flex;
    flex-direction: column;
    transition: border-color .15s, transform .15s;
    cursor: pointer;
  }
  .card:hover { border-color: var(--blue); transform: translateY(-2px); }
  .card-head {
    display: flex;
    justify-content: space-between;
    align-items: center;
    padding: 10px 14px;
    background: var(--panel2);
    border-bottom: 1px solid var(--border);
    gap: 8px;
  }
  .state-badge {
    font-size: 10.5px;
    font-weight: 800;
    padding: 2px 8px;
    border-radius: 6px;
    text-transform: uppercase;
  }
  .state-HOT { background: rgba(16,185,129,.16); color: #34d399; border: 1px solid rgba(16,185,129,.4); }
  .state-FROZEN { background: rgba(59,130,246,.16); color: #93c5fd; border: 1px solid rgba(59,130,246,.4); }
  .state-COLD { background: rgba(139,92,246,.16); color: #c4b5fd; border: 1px solid rgba(139,92,246,.4); }
  .thumb-wrap {
    aspect-ratio: 16 / 10;
    background: #04070d;
    display: flex;
    align-items: center;
    justify-content: center;
    color: var(--muted);
    font-size: 12px;
    overflow: hidden;
  }
  .thumb-wrap img { width: 100%; height: 100%; object-fit: cover; display: block; }
  .card-body { padding: 11px 14px; font-size: 12.5px; color: var(--muted); display: flex; flex-direction: column; gap: 6px; }
  .url-line { color: var(--text); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; font-size: 12px; }
  .stage-backdrop {
    position: fixed;
    inset: 0;
    background: rgba(2, 5, 11, 0.85);
    display: none;
    z-index: 40;
    padding: 18px;
    overflow: auto;
  }
  .stage-backdrop.open { display: flex; justify-content: center; align-items: flex-start; }
  .stage {
    width: 100%;
    max-width: 1380px;
    background: var(--panel);
    border: 1px solid var(--border);
    border-radius: 16px;
    overflow: hidden;
  }
  .stage-top {
    display: flex;
    flex-wrap: wrap;
    justify-content: space-between;
    align-items: center;
    gap: 10px;
    padding: 12px 16px;
    background: var(--panel2);
    border-bottom: 1px solid var(--border);
  }
  .stage-main {
    display: grid;
    grid-template-columns: 1.55fr 1fr;
    gap: 0;
    min-height: 540px;
  }
  @media (max-width: 980px) { .stage-main { grid-template-columns: 1fr; } }
  .viewport-pane {
    padding: 14px;
    border-right: 1px solid var(--border);
    display: flex;
    flex-direction: column;
    gap: 10px;
    background: #04070d;
  }
  .stage-img {
    width: 100%;
    border: 1px solid var(--border);
    border-radius: 8px;
    cursor: crosshair;
    display: block;
  }
  .side-pane { padding: 14px; display: flex; flex-direction: column; gap: 12px; overflow: auto; max-height: 78vh; }
  .box {
    background: var(--bg);
    border: 1px solid var(--border);
    border-radius: 10px;
    padding: 10px 12px;
  }
  .box h4 { margin: 0 0 8px; font-size: 12px; text-transform: uppercase; letter-spacing: .06em; color: var(--emerald); }
  .ref-list { display: flex; flex-direction: column; gap: 5px; max-height: 170px; overflow: auto; }
  .ref-row {
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 6px;
    font-size: 12px;
    padding: 4px 6px;
    border-radius: 6px;
    background: var(--panel);
  }
  pre.log { margin: 0; font-size: 11.5px; color: #cbd5e1; white-space: pre-wrap; max-height: 360px; overflow: auto; }
  .err { color: #fca5a5; }
  .quick-keys { display: flex; flex-wrap: wrap; gap: 6px; align-items: center; }
  .quick-keys button { padding: 4px 9px; font-size: 11.5px; }
  .tabs { display: flex; gap: 4px; border-bottom: 1px solid var(--border); padding-bottom: 8px; }
  .tab-btn { padding: 5px 10px; font-size: 12px; border-radius: 7px; background: var(--bg); color: var(--muted); border: 1px solid var(--border); }
  .tab-btn.active { background: #064e3b; border-color: var(--emerald); color: #ecfdf5; }
  .tab-panel { display: none; }
  .tab-panel.active { display: block; }
</style>
</head>
<body>
<header>
  <div class="brand"><span class="dot"></span><span>Play<span style="color:var(--emerald)">Right</span></span><span class="mono" style="font-size:12px;color:var(--muted);font-weight:500">Mission Control</span></div>
  <div class="pills" id="stats-pills">
    <span class="pill">Loading daemon...</span>
  </div>
</header>
<main>
  <div class="toolbar">
    <input id="new-sid" class="mono" placeholder="session (e.g. demo)" style="width:150px" />
    <input id="new-url" class="mono" placeholder="https://example.com or http://localhost:3000" style="flex:1;min-width:240px" />
    <select id="new-engine">
      <option value="">Default Engine</option>
      <option value="chromium">Chromium</option>
      <option value="webkit">WebKit</option>
    </select>
    <select id="new-auth"><option value="">No Auth Profile</option></select>
    <button class="primary" onclick="openNewSession()">Open Session</button>
    <label style="display:flex;align-items:center;gap:6px;font-size:12.5px;color:var(--muted)">
      <input type="checkbox" id="auto-poll" checked /> Auto-poll 2s
    </label>
    <button onclick="refreshOverview()">Refresh Now</button>
  </div>
  <div class="grid" id="session-grid"></div>
</main>

<div class="stage-backdrop" id="stage-modal">
  <div class="stage">
    <div class="stage-top">
      <div style="display:flex;align-items:center;gap:10px;flex-wrap:wrap">
        <strong class="mono" id="st-sid">session</strong>
        <span class="state-badge" id="st-badge">HOT</span>
        <span class="mono" id="st-meta" style="font-size:12px;color:var(--muted)"></span>
      </div>
      <div style="display:flex;gap:8px;flex-wrap:wrap">
        <button onclick="act('snap')">Live Snap</button>
        <button onclick="togglePin()" id="btn-pin">Pin</button>
        <button onclick="saveAuthPrompt()">Save Auth Vault</button>
        <button onclick="copyExportSpec()">Copy Spec</button>
        <button class="primary" onclick="copyAiPrompt()">Copy Prompt for AI</button>
        <button class="danger" onclick="closeTargetSession()">Close Tab</button>
        <button onclick="closeModal()">Close View</button>
      </div>
    </div>
    <div class="stage-main">
      <div class="viewport-pane">
        <div style="display:flex;gap:8px;flex-wrap:wrap">
          <input id="stage-url" class="mono" style="flex:1;min-width:180px" placeholder="https://..." />
          <button class="primary" onclick="navStage()">Go</button>
          <button onclick="reloadStage()">Reload</button>
        </div>
        <div class="quick-keys">
          <input id="stage-key" class="mono" placeholder="Key (Enter)" style="width:120px" />
          <button onclick="sendKey()">Press</button>
          <button onclick="pressQuickKey('Enter')">Enter</button>
          <button onclick="pressQuickKey('Tab')">Tab</button>
          <button onclick="pressQuickKey('Escape')">Escape</button>
          <button onclick="pressQuickKey('Backspace')">Backspace</button>
        </div>
        <img id="stage-img" class="stage-img" alt="Live session frame" onclick="clickCanvas(event)" />
        <div class="mono" style="font-size:11.5px;color:var(--muted)" id="action-status">Click anywhere on the screenshot to send a remote pointer click.</div>
      </div>
      <div class="side-pane">
        <div class="tabs" id="stage-tabs">
          <button class="tab-btn active" data-tab="refs" onclick="setStageTab('refs')">Refs</button>
          <button class="tab-btn" data-tab="console" onclick="setStageTab('console')">Console</button>
          <button class="tab-btn" data-tab="network" onclick="setStageTab('network')">Network</button>
          <button class="tab-btn" data-tab="export" onclick="setStageTab('export')">Export Spec</button>
        </div>
        <div class="box tab-panel active" id="panel-refs">
          <h4>Interactive @refs</h4>
          <div style="display:flex;gap:6px;margin-bottom:8px">
            <input id="batch-input" class="mono" style="flex:1" placeholder="do: fill @1 &quot;hi&quot; | click @2" />
            <button onclick="runBatch()">Run do</button>
          </div>
          <div class="ref-list" id="st-refs"></div>
        </div>
        <div class="box tab-panel" id="panel-console">
          <h4>Console (redacted)</h4>
          <pre class="log" id="st-con"></pre>
        </div>
        <div class="box tab-panel" id="panel-network">
          <h4>Network (redacted)</h4>
          <pre class="log" id="st-net"></pre>
        </div>
        <div class="box tab-panel" id="panel-export">
          <div style="display:flex;justify-content:space-between;align-items:center;margin-bottom:8px">
            <h4 style="margin:0">Exported @crewkit/playright Spec</h4>
            <button class="primary" style="padding:3px 9px;font-size:11.5px" onclick="copyExportSpec()">Copy Spec</button>
          </div>
          <pre class="log" id="st-export"></pre>
        </div>
      </div>
    </div>
  </div>
</div>

<script>
const TOKEN = "__PR_TOKEN__";
let currentOverview = { status: null, sessions: [], profiles: [] };
let activeSession = null;
let activePinned = false;
let activeViewport = { width: null, height: null };
let activeStageTab = "refs";
let refreshInFlight = false;

async function api(path, opts = {}) {
  const headers = Object.assign({ "X-PlayRight-Token": TOKEN }, opts.headers || {});
  const res = await fetch(path, Object.assign({}, opts, { headers }));
  if (!res.ok) {
    const txt = await res.text();
    throw new Error(txt || ("HTTP " + res.status));
  }
  return await res.json();
}

function el(tag, attrs, ...children) {
  const node = document.createElement(tag);
  if (attrs) {
    for (const [k, v] of Object.entries(attrs)) {
      if (k === "className") node.className = v;
      else if (k === "style") node.setAttribute("style", v);
      else if (k === "dataset") {
        for (const [dk, dv] of Object.entries(v)) node.dataset[dk] = String(dv);
      } else if (v !== undefined && v !== null) {
        node.setAttribute(k, String(v));
      }
    }
  }
  for (const ch of children) {
    if (ch === undefined || ch === null) continue;
    node.appendChild(typeof ch === "string" || typeof ch === "number" ? document.createTextNode(String(ch)) : ch);
  }
  return node;
}

async function refreshOverview() {
  if (refreshInFlight) return;
  refreshInFlight = true;
  try {
    currentOverview = await api("/api/overview");
    renderOverview();
    if (activeSession) await refreshStage();
  } catch (e) {
    console.error(e);
  } finally {
    refreshInFlight = false;
  }
}

function renderOverview() {
  const st = currentOverview.status || {};
  const rssMb = ((st.total_rss_bytes || 0) / (1024 * 1024)).toFixed(1);
  const chr = st.chromium_pid ? ("Chrome #" + st.chromium_pid) : "Chrome idle";
  const wk = st.webkit_pid ? ("WebKit #" + st.webkit_pid) : "WebKit idle";
  document.getElementById("stats-pills").replaceChildren(
    el("span", { className: "pill" }, el("strong", null, rssMb + " MB"), " Total RSS"),
    el(
      "span",
      { className: "pill" },
      el("strong", { style: "color:#34d399" }, st.hot_tabs || 0),
      " HOT · ",
      el("strong", { style: "color:#93c5fd" }, st.frozen_tabs || 0),
      " FROZEN · ",
      el("strong", { style: "color:#c4b5fd" }, st.cold_tabs || 0),
      " COLD"
    ),
    el("span", { className: "pill mono" }, chr + " | " + wk),
    el("span", { className: "pill" }, "Vaults: ", el("strong", null, (currentOverview.profiles || []).length))
  );

  const sel = document.getElementById("new-auth");
  const prevVal = sel.value;
  sel.replaceChildren(
    el("option", { value: "" }, "No Auth Profile"),
    ...(currentOverview.profiles || []).map(p =>
      el("option", { value: p.name }, `--as ${p.name} (${p.cookie_count} cookies)`)
    )
  );
  if (prevVal) sel.value = prevVal;

  const grid = document.getElementById("session-grid");
  const sessions = currentOverview.sessions || [];
  if (!sessions.length) {
    grid.replaceChildren(
      el(
        "div",
        { className: "box", style: "grid-column:1/-1;text-align:center;color:var(--muted);padding:36px" },
        "No sessions active yet. Launch a session above or run ",
        el("code", null, "playright open <url>"),
        " in any agent terminal."
      )
    );
    return;
  }

  const ts = Date.now();
  grid.replaceChildren(
    ...sessions.map(s => {
      const stateStr = String(s.state || "");
      const badgeCls = "state-" + stateStr.replace(/[^A-Za-z0-9_-]/g, "");
      const thumbNode = s.last_frame_path
        ? el("img", { src: `/api/frame?id=${encodeURIComponent(s.session_id)}&t=${ts}`, alt: s.session_id })
        : el("span", null, "No frame captured yet");
      return el(
        "div",
        { className: "card", dataset: { sessionId: s.session_id } },
        el(
          "div",
          { className: "card-head" },
          el("strong", { className: "mono" }, s.session_id + (s.pinned ? " [PIN]" : "")),
          el(
            "div",
            { style: "display:flex;gap:6px;align-items:center" },
            el("span", { className: "mono", style: "font-size:11px;color:var(--muted)" }, s.engine),
            el("span", { className: "state-badge " + badgeCls }, stateStr)
          )
        ),
        el("div", { className: "thumb-wrap" }, thumbNode),
        el(
          "div",
          { className: "card-body" },
          el("div", { className: "url-line mono" }, s.url),
          el(
            "div",
            { style: "display:flex;justify-content:space-between;font-size:11.5px" },
            el("span", null, "idle " + s.idle_secs + "s"),
            el("span", null, s.auth_profile ? ("as=" + s.auth_profile) : "clean ctx")
          )
        )
      );
    })
  );
}

async function openNewSession() {
  const sid = document.getElementById("new-sid").value.trim() || ("watch-" + Math.floor(Math.random() * 900 + 100));
  const url = document.getElementById("new-url").value.trim() || "https://example.com";
  const engine = document.getElementById("new-engine").value || null;
  const as_profile = document.getElementById("new-auth").value || null;
  await api("/api/action", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ session_id: sid, action: "open", url, engine, as_profile })
  });
  await refreshOverview();
  openStage(sid);
}

async function openStage(sid) {
  activeSession = sid;
  activeViewport = { width: null, height: null };
  document.getElementById("stage-modal").classList.add("open");
  setStageTab("refs");
  await refreshStage();
}

function setStageTab(tab) {
  activeStageTab = tab;
  document.querySelectorAll("#stage-tabs .tab-btn").forEach(btn => {
    btn.classList.toggle("active", btn.dataset.tab === tab);
  });
  ["refs", "console", "network", "export"].forEach(name => {
    const panel = document.getElementById("panel-" + name);
    if (panel) panel.classList.toggle("active", name === tab);
  });
  if (activeSession) {
    if (tab === "console") refreshConsoleTab();
    else if (tab === "network") refreshNetworkTab();
    else if (tab === "export") refreshExportTab();
  }
}

async function refreshConsoleTab() {
  if (!activeSession) return;
  try {
    const data = await api(`/api/console?id=${encodeURIComponent(activeSession)}`);
    const lines = (data.events || []).map(ev => {
      const k = ev.kind || {};
      return `[${k.type || "log"}] ${k.message || ""}`;
    }).join("\n");
    document.getElementById("st-con").textContent = lines || "No console output.";
  } catch (e) {
    document.getElementById("st-con").textContent = "Console error: " + String(e.message || e);
  }
}

async function refreshNetworkTab() {
  if (!activeSession) return;
  try {
    const data = await api(`/api/network?id=${encodeURIComponent(activeSession)}`);
    const lines = (data.events || []).map(ev => {
      const k = ev.kind || {};
      return k.status ? `${k.method} ${k.status} ${k.url}` : `${k.method || ""} ${k.url || ""} ${k.error_text || ""}`;
    }).join("\n");
    document.getElementById("st-net").textContent = lines || "No network events.";
  } catch (e) {
    document.getElementById("st-net").textContent = "Network error: " + String(e.message || e);
  }
}

async function refreshExportTab() {
  if (!activeSession) return "";
  const pre = document.getElementById("st-export");
  pre.textContent = "Generating redacted spec...";
  try {
    const data = await api("/api/export-test", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ id: activeSession, name: "mission control flow" })
    });
    const spec = data.spec || "";
    pre.textContent = spec || "No recorded actions yet.";
    return spec;
  } catch (e) {
    pre.textContent = "Export error: " + String(e.message || e);
    return "";
  }
}

function closeModal() {
  activeSession = null;
  activeViewport = { width: null, height: null };
  document.getElementById("stage-modal").classList.remove("open");
}

async function refreshStage() {
  if (!activeSession) return;
  const s = (currentOverview.sessions || []).find(x => x.session_id === activeSession);
  if (!s) return;
  activePinned = !!s.pinned;
  document.getElementById("st-sid").textContent = s.session_id;
  const badge = document.getElementById("st-badge");
  badge.textContent = s.state;
  badge.className = "state-badge state-" + s.state;
  document.getElementById("st-meta").textContent = `${s.engine} · idle ${s.idle_secs}s` + (s.auth_profile ? ` · as=${s.auth_profile}` : "");
  document.getElementById("btn-pin").textContent = activePinned ? "Unpin" : "Pin";
  const urlInput = document.getElementById("stage-url");
  if (document.activeElement !== urlInput) urlInput.value = s.url;

  const img = document.getElementById("stage-img");
  if (s.last_frame_path) {
    img.src = `/api/frame?id=${encodeURIComponent(activeSession)}&t=${Date.now()}`;
  } else {
    img.removeAttribute("src");
  }

  try {
    const det = await api(`/api/session?id=${encodeURIComponent(activeSession)}`);
    if (det.capsule && det.capsule.viewport_width && det.capsule.viewport_height) {
      activeViewport = { width: det.capsule.viewport_width, height: det.capsule.viewport_height };
    }
    const refs = (det.capsule && det.capsule.refs) ? det.capsule.refs : [];
    const refsEl = document.getElementById("st-refs");
    if (refs.length) {
      refsEl.replaceChildren(
        ...refs.slice(0, 40).map(r =>
          el(
            "div",
            { className: "ref-row" },
            el(
              "span",
              { className: "mono", style: "overflow:hidden;text-overflow:ellipsis;white-space:nowrap" },
              el("strong", { style: "color:var(--emerald)" }, "@" + r.ref_id),
              ` [${r.role}] "${r.name}"`
            ),
            el(
              "button",
              { style: "padding:2px 7px;font-size:11px", dataset: { refTarget: "@" + r.ref_id } },
              "Click"
            )
          )
        )
      );
    } else {
      refsEl.replaceChildren(
        el("div", { className: "mono", style: "font-size:11.5px;color:var(--muted)" }, "Run Live Snap to inspect @refs.")
      );
    }

    const net = (det.network || []).slice(-18).map(ev => {
      const k = ev.kind || {};
      return k.status ? `${k.method} ${k.status} ${k.url}` : `${k.method || ""} ${k.url || ""} ${k.error_text || ""}`;
    }).join("\n");
    document.getElementById("st-net").textContent = net || "No network events.";

    const con = (det.console || []).slice(-18).map(ev => {
      const k = ev.kind || {};
      return `[${k.type}] ${k.message || ""}`;
    }).join("\n");
    document.getElementById("st-con").textContent = con || "No console output.";
  } catch (e) {
    document.getElementById("action-status").textContent = "Detail error: " + e.message;
  }
}

async function act(action, extra = {}) {
  if (!activeSession) return;
  const statusEl = document.getElementById("action-status");
  statusEl.textContent = "Running " + action + "...";
  try {
    const resp = await api("/api/action", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(Object.assign({ session_id: activeSession, action }, extra))
    });
    if (resp.status === "error") {
      statusEl.replaceChildren(el("span", { className: "err" }, resp.error?.message || "Action failed"));
    } else {
      statusEl.textContent = `Completed ${action} in ${resp.elapsed_ms || 0}ms.`;
    }
    await refreshOverview();
    return resp;
  } catch (e) {
    statusEl.replaceChildren(el("span", { className: "err" }, e.message || String(e)));
  }
}

async function clickCanvas(ev) {
  const img = ev.currentTarget;
  if (!img.naturalWidth || !img.clientWidth) return;
  const cssW = (activeViewport && activeViewport.width) ? activeViewport.width : img.naturalWidth;
  const cssH = (activeViewport && activeViewport.height) ? activeViewport.height : img.naturalHeight;
  const x = Math.round(ev.offsetX * (cssW / img.clientWidth));
  const y = Math.round(ev.offsetY * (cssH / img.clientHeight));
  await act("click_at", { x, y });
}

function splitBatchSteps(raw) {
  const out = [];
  let cur = "";
  let quote = null;
  for (let i = 0; i < raw.length; i++) {
    const ch = raw[i];
    if (ch === "\\" && i + 1 < raw.length && (raw[i + 1] === "|" || raw[i + 1] === "\\")) {
      cur += raw[++i];
      continue;
    }
    if ((ch === "\"" || ch === "'") && (!quote || quote === ch)) {
      quote = quote ? null : ch;
      cur += ch;
      continue;
    }
    if (ch === "|" && !quote) {
      const t = cur.trim();
      if (t) out.push(t);
      cur = "";
      continue;
    }
    cur += ch;
  }
  const t = cur.trim();
  if (t) out.push(t);
  return out;
}

async function postEndpoint(path, body, label) {
  if (!activeSession) return null;
  const statusEl = document.getElementById("action-status");
  statusEl.textContent = "Running " + label + "...";
  try {
    const resp = await api(path, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body)
    });
    if (resp && resp.status === "error") {
      statusEl.replaceChildren(el("span", { className: "err" }, resp.error?.message || (label + " failed")));
    } else {
      statusEl.textContent = "Completed " + label + ".";
    }
    await refreshOverview();
    return resp;
  } catch (e) {
    statusEl.replaceChildren(el("span", { className: "err" }, e.message || String(e)));
    return null;
  }
}

async function clickRef(target) { await act("click_ref", { target }); }
async function navStage() {
  const url = document.getElementById("stage-url").value.trim();
  if (!url) return;
  await postEndpoint("/api/navigate", { id: activeSession, url }, "navigate");
}
async function reloadStage() {
  const url = document.getElementById("stage-url").value.trim();
  if (!url) return;
  await postEndpoint("/api/navigate", { id: activeSession, url }, "reload");
}
async function sendKey() {
  const key = document.getElementById("stage-key").value.trim() || "Enter";
  await postEndpoint("/api/press", { id: activeSession, key }, "press " + key);
}
async function pressQuickKey(key) {
  await postEndpoint("/api/press", { id: activeSession, key }, "press " + key);
}
async function togglePin() {
  await postEndpoint(activePinned ? "/api/unpin" : "/api/pin", { id: activeSession }, activePinned ? "unpin" : "pin");
}
async function closeTargetSession() { await act("close"); closeModal(); }
async function saveAuthPrompt() {
  const name = prompt("Auth Vault profile name (e.g. admin):");
  if (name && name.trim()) await act("auth_save", { name: name.trim() });
}
async function runBatch() {
  const raw = document.getElementById("batch-input").value.trim();
  if (!raw) return;
  const steps = splitBatchSteps(raw);
  if (!steps.length) return;
  await act("do", { steps });
}
async function copyExportSpec() {
  if (!activeSession) return;
  const statusEl = document.getElementById("action-status");
  setStageTab("export");
  const spec = await refreshExportTab();
  if (!spec) return;
  if (navigator.clipboard && navigator.clipboard.writeText) {
    try {
      await navigator.clipboard.writeText(spec);
      statusEl.textContent = "Copied redacted .spec.ts to clipboard.";
      return;
    } catch (_) {}
  }
  statusEl.textContent = "Redacted .spec.ts rendered in Export Spec tab.";
}
async function copyAiPrompt() {
  if (!activeSession) return;
  const statusEl = document.getElementById("action-status");
  statusEl.textContent = "Building redacted AI prompt...";
  try {
    const data = await api(`/api/ai-prompt?id=${encodeURIComponent(activeSession)}`);
    const md = data.markdown || "";
    if (navigator.clipboard && navigator.clipboard.writeText) {
      await navigator.clipboard.writeText(md);
      statusEl.textContent = "Copied redacted AI prompt to clipboard.";
    } else {
      setStageTab("export");
      document.getElementById("st-export").textContent = md;
      statusEl.textContent = "Redacted AI prompt rendered in Export tab (clipboard unavailable).";
    }
  } catch (e) {
    statusEl.textContent = "AI prompt error: " + String(e.message || e);
  }
}

document.getElementById("session-grid").addEventListener("click", (ev) => {
  const card = ev.target.closest(".card[data-session-id]");
  if (card) openStage(card.dataset.sessionId);
});
document.getElementById("st-refs").addEventListener("click", (ev) => {
  const btn = ev.target.closest("button[data-ref-target]");
  if (btn) clickRef(btn.dataset.refTarget);
});

refreshOverview();
setInterval(() => {
  if (document.getElementById("auto-poll").checked) refreshOverview();
}, 2000);
</script>
</body>
</html>
"##;

#[derive(Debug, Deserialize)]
struct NavigateBody {
    id: String,
    url: String,
}

#[derive(Debug, Deserialize)]
struct PressBody {
    id: String,
    key: String,
}

#[derive(Debug, Deserialize)]
struct SessionIdBody {
    id: String,
}

#[derive(Debug, Deserialize)]
struct ExportTestBody {
    id: String,
    #[serde(default)]
    name: Option<String>,
}

pub(crate) fn validate_watch_navigate_url(raw: &str) -> Result<String, String> {
    crate::explore_cmd::validate_http_url(raw).map_err(|e| e.to_string())
}

pub(crate) fn validate_watch_press_key(raw: &str) -> Result<String, String> {
    if raw.chars().any(|c| c.is_control() || c == '\0') {
        return Err("key contains invalid control characters".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err("key must be between 1 and 64 characters".to_string());
    }
    Ok(trimmed.to_string())
}

pub(crate) fn redact_json_strings(val: &Value) -> Value {
    match val {
        Value::String(s) => Value::String(crate::trace_viewer::redact_ai_prompt_secrets(s)),
        Value::Array(arr) => Value::Array(arr.iter().map(redact_json_strings).collect()),
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), redact_json_strings(v));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn validate_post_origin_and_ctype(
    headers: &HashMap<String, String>,
    bound_port: u16,
) -> Result<(), (&'static str, &'static str)> {
    if let Some(origin) = headers.get("origin") {
        let allowed_ip = format!("http://127.0.0.1:{bound_port}");
        let allowed_host = format!("http://localhost:{bound_port}");
        if origin != &allowed_ip && origin != &allowed_host {
            return Err(("403 Forbidden", "forbidden origin"));
        }
    }
    let ctype_ok = headers
        .get("content-type")
        .map(|c| c.trim().to_ascii_lowercase().starts_with("application/json"))
        .unwrap_or(false);
    if !ctype_ok {
        return Err((
            "415 Unsupported Media Type",
            "Content-Type must be application/json",
        ));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
struct ActionBody {
    session_id: String,
    action: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    engine: Option<String>,
    #[serde(default)]
    as_profile: Option<String>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    x: Option<f64>,
    #[serde(default)]
    y: Option<f64>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    steps: Option<Vec<String>>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    test_name: Option<String>,
}

pub async fn run_watch(paths: RuntimePaths, port: u16, no_open: bool) -> anyhow::Result<()> {
    paths.ensure_dirs()?;
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    let bound_port = listener.local_addr()?.port();
    let token = Arc::new(generate_access_token());
    let launch_url = format!("http://127.0.0.1:{bound_port}/?token={token}");

    println!("PlayRight Mission Control: {launch_url}");
    if !no_open {
        open_in_os_browser(&launch_url);
    }

    let paths = Arc::new(paths);
    let conn_sem = Arc::new(Semaphore::new(WATCH_CONN_LIMIT));
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let p = Arc::clone(&paths);
                let tok = Arc::clone(&token);
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = tokio::time::timeout(
                        Duration::from_secs(15),
                        handle_http(stream, &p, &tok, bound_port),
                    )
                    .await;
                });
            }
        }
    }
    Ok(())
}

fn generate_access_token() -> String {
    let mut buf = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        if f.read_exact(&mut buf).is_ok() {
            return buf.iter().map(|b| format!("{b:02x}")).collect();
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    format!("{:016x}{:016x}", nanos as u64, (nanos >> 64) as u64 ^ std::process::id() as u64)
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

async fn read_http_request(stream: &mut TcpStream) -> anyhow::Result<ReadReqOutcome> {
    let mut raw = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            if raw.is_empty() {
                return Ok(ReadReqOutcome::Eof);
            }
            anyhow::bail!("unexpected EOF while reading HTTP headers");
        }
        raw.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_double_crlf(&raw) {
            header_end = pos;
            break;
        }
        if raw.len() > 64 * 1024 {
            return Ok(ReadReqOutcome::PayloadTooLarge);
        }
    }

    let hdr_str = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let mut lines = hdr_str.lines();
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let target = parts.next().unwrap_or("/").to_string();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_len: usize = match headers.get("content-length") {
        Some(raw_len) => match raw_len.parse::<usize>() {
            Ok(n) if n > MAX_WATCH_BODY_BYTES => return Ok(ReadReqOutcome::PayloadTooLarge),
            Ok(n) => n,
            Err(_) => return Ok(ReadReqOutcome::BadRequest("invalid Content-Length")),
        },
        None => 0,
    };

    let mut body = raw[(header_end + 4)..].to_vec();
    if body.len() > MAX_WATCH_BODY_BYTES {
        return Ok(ReadReqOutcome::PayloadTooLarge);
    }
    while body.len() < content_len {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        let need = (content_len - body.len()).min(n);
        body.extend_from_slice(&tmp[..need]);
    }
    body.truncate(content_len);

    Ok(ReadReqOutcome::Request {
        method,
        target,
        headers,
        body,
    })
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_query_params(raw_query: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for pair in raw_query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(percent_decode(k), percent_decode(v));
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn extract_cookie(headers: &HashMap<String, String>, name: &str) -> Option<String> {
    let raw = headers.get("cookie")?;
    for part in raw.split(';') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim() == name {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let len_eq = usize::from(ab.len() == bb.len());
    let max_len = ab.len().max(bb.len());
    let mut diff: u8 = 0;
    for i in 0..max_len {
        let x = *ab.get(i).unwrap_or(&0);
        let y = *bb.get(i).unwrap_or(&0);
        diff |= x ^ y;
    }
    len_eq == 1 && diff == 0
}

fn has_valid_header_token(headers: &HashMap<String, String>, token: &str) -> bool {
    headers
        .get("x-playright-token")
        .map(|s| constant_time_eq(s, token))
        .unwrap_or(false)
}

fn has_valid_frame_auth(headers: &HashMap<String, String>, token: &str) -> bool {
    if has_valid_header_token(headers, token) {
        return true;
    }
    if let Some(sfs) = headers.get("sec-fetch-site") {
        let sfs_l = sfs.trim().to_ascii_lowercase();
        if sfs_l != "same-origin" {
            return false;
        }
    }
    extract_cookie(headers, "pr_watch_tok")
        .map(|s| constant_time_eq(&s, token))
        .unwrap_or(false)
}

fn is_valid_profile_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.contains("..")
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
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

async fn write_json_resp(
    stream: &mut TcpStream,
    status: &str,
    val: &Value,
) -> anyhow::Result<()> {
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

async fn handle_http(
    mut stream: TcpStream,
    paths: &RuntimePaths,
    token: &str,
    bound_port: u16,
) -> anyhow::Result<()> {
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
                &json!({ "error": "payload too large" }),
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

    if !crate::trace_viewer::is_allowed_host_header(&headers, "127.0.0.1", bound_port) {
        write_json_resp(
            &mut stream,
            "403 Forbidden",
            &json!({ "error": "invalid Host header rejected" }),
        )
        .await?;
        return Ok(());
    }

    let (path, raw_query) = target.split_once('?').unwrap_or((target.as_str(), ""));
    let query = parse_query_params(raw_query);

    if method == "GET" && path == "/" {
        let qtok = query.get("token").map(String::as_str);
        if let Some(qt) = qtok {
            if constant_time_eq(qt, token) {
                let cookie_hdr = format!("pr_watch_tok={token}; Path=/; HttpOnly; SameSite=Strict");
                write_http_resp(
                    &mut stream,
                    "302 Found",
                    "text/plain; charset=utf-8",
                    &[
                        ("Set-Cookie", &cookie_hdr),
                        ("Location", "/"),
                        ("Cache-Control", "no-store"),
                    ],
                    b"",
                )
                .await?;
                return Ok(());
            }
            write_http_resp(
                &mut stream,
                "403 Forbidden",
                "text/plain; charset=utf-8",
                &[("Cache-Control", "no-store")],
                b"Forbidden: invalid Mission Control token.",
            )
            .await?;
            return Ok(());
        }

        let ctok = extract_cookie(&headers, "pr_watch_tok");
        match ctok.as_deref() {
            None => {
                write_http_resp(
                    &mut stream,
                    "401 Unauthorized",
                    "text/plain; charset=utf-8",
                    &[("Cache-Control", "no-store")],
                    b"Unauthorized: open PlayRight Mission Control via the tokenized URL printed in your terminal.",
                )
                .await?;
                return Ok(());
            }
            Some(c) if !constant_time_eq(c, token) => {
                write_http_resp(
                    &mut stream,
                    "403 Forbidden",
                    "text/plain; charset=utf-8",
                    &[("Cache-Control", "no-store")],
                    b"Forbidden: invalid Mission Control token.",
                )
                .await?;
                return Ok(());
            }
            Some(_) => {}
        }
        let html = WATCH_HTML.replace("__PR_TOKEN__", token);
        write_http_resp(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            &[
                ("Cache-Control", "no-store"),
                ("Content-Security-Policy", WATCH_CSP),
            ],
            html.as_bytes(),
        )
        .await?;
        return Ok(());
    }

    if (method == "GET" && path == "/api/frame") && has_valid_frame_auth(&headers, token) {
        // Allowed for same-origin <img> tags or header-authenticated requests; handled below.
    } else if !headers.contains_key("x-playright-token") {
        write_json_resp(&mut stream, "401 Unauthorized", &json!({ "error": "unauthorized" })).await?;
        return Ok(());
    } else if !has_valid_header_token(&headers, token) {
        write_json_resp(&mut stream, "403 Forbidden", &json!({ "error": "forbidden" })).await?;
        return Ok(());
    }

    match (method.as_str(), path) {
        ("GET", "/api/overview") => {
            let st_resp = send_command(paths, "default", Command::Status, true).await?;
            let list_resp = send_command(paths, "default", Command::ListSessions, true).await?;
            let auth_resp = send_command(paths, "default", Command::AuthList, true).await?;

            let status_val = match st_resp.data {
                Some(ResponsePayload::Status(s)) => serde_json::to_value(s)?,
                _ => Value::Null,
            };
            let sessions_val = match list_resp.data {
                Some(ResponsePayload::Sessions(list)) => serde_json::to_value(list)?,
                _ => json!([]),
            };
            let profiles_val = match auth_resp.data {
                Some(ResponsePayload::AuthList(list)) => serde_json::to_value(list)?,
                _ => json!([]),
            };

            write_json_resp(
                &mut stream,
                "200 OK",
                &json!({
                    "status": status_val,
                    "sessions": sessions_val,
                    "profiles": profiles_val,
                }),
            )
            .await?;
        }
        ("GET", "/api/session") => {
            let Some(sid) = query.get("id") else {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": "missing id" }))
                    .await?;
                return Ok(());
            };
            if let Err(msg) = validate_session_id(sid) {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
                return Ok(());
            }

            let list_resp = send_command(paths, "default", Command::ListSessions, true).await?;
            let has_frame = match list_resp.data {
                Some(ResponsePayload::Sessions(ref list)) => list
                    .iter()
                    .find(|s| s.session_id == *sid)
                    .and_then(|s| s.last_frame_path.as_ref())
                    .is_some(),
                _ => false,
            };

            let capsule_val = if has_frame {
                let snap_resp = send_command(
                    paths,
                    sid,
                    Command::Snap(SnapOpts {
                        full_page: false,
                        raw_only: false,
                        cached: true,
                        out_path: None,
                    }),
                    true,
                )
                .await?;
                match snap_resp.data {
                    Some(ResponsePayload::Capsule(cap)) => serde_json::to_value(cap)?,
                    _ => Value::Null,
                }
            } else {
                Value::Null
            };

            let con_resp = send_command(
                paths,
                sid,
                Command::GetConsole {
                    errors_only: false,
                    clear: false,
                    limit: 40,
                },
                true,
            )
            .await?;
            let net_resp = send_command(
                paths,
                sid,
                Command::GetNetwork {
                    errors_only: false,
                    clear: false,
                    limit: 40,
                    since_seq: 0,
                    include_started: false,
                },
                true,
            )
            .await?;

            let console_val = match con_resp.data {
                Some(ResponsePayload::TelemetryList(ev)) => {
                    redact_json_strings(&serde_json::to_value(ev)?)
                }
                _ => json!([]),
            };
            let network_val = match net_resp.data {
                Some(ResponsePayload::TelemetryList(ev)) => {
                    redact_json_strings(&serde_json::to_value(ev)?)
                }
                _ => json!([]),
            };

            write_json_resp(
                &mut stream,
                "200 OK",
                &json!({
                    "capsule": capsule_val,
                    "console": console_val,
                    "network": network_val,
                }),
            )
            .await?;
        }
        ("GET", "/api/ai-prompt") => {
            let Some(sid) = query.get("id") else {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": "missing id" }))
                    .await?;
                return Ok(());
            };
            if let Err(msg) = validate_session_id(sid) {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
                return Ok(());
            }

            let list_resp = send_command(paths, "default", Command::ListSessions, true).await?;
            let session_info = match list_resp.data {
                Some(ResponsePayload::Sessions(ref list)) => {
                    list.iter().find(|s| s.session_id == *sid).cloned()
                }
                _ => None,
            };
            let Some(sess) = session_info else {
                write_json_resp(
                    &mut stream,
                    "404 Not Found",
                    &json!({ "error": format!("session not found: {sid}") }),
                )
                .await?;
                return Ok(());
            };

            let capsule_opt = if sess.last_frame_path.is_some() {
                let snap_resp = send_command(
                    paths,
                    sid,
                    Command::Snap(SnapOpts {
                        full_page: false,
                        raw_only: false,
                        cached: true,
                        out_path: None,
                    }),
                    true,
                )
                .await?;
                match snap_resp.data {
                    Some(ResponsePayload::Capsule(cap)) => Some(cap),
                    _ => None,
                }
            } else {
                None
            };

            let con_resp = send_command(
                paths,
                sid,
                Command::GetConsole {
                    errors_only: false,
                    clear: false,
                    limit: 20,
                },
                true,
            )
            .await?;
            let net_resp = send_command(
                paths,
                sid,
                Command::GetNetwork {
                    errors_only: false,
                    clear: false,
                    limit: 20,
                    since_seq: 0,
                    include_started: false,
                },
                true,
            )
            .await?;

            use std::fmt::Write as _;
            let mut md = String::with_capacity(1024);
            let _ = writeln!(md, "# PlayRight Mission Control Debug Context\n");
            let _ = writeln!(
                md,
                "- **Session:** `{}` ({:?} · {:?})",
                sess.session_id, sess.engine, sess.state
            );
            let _ = writeln!(md, "- **URL:** `{}`", sess.url);
            if let Some(ref cap) = capsule_opt {
                if let (Some(w), Some(h)) = (cap.viewport_width, cap.viewport_height) {
                    let _ = writeln!(md, "- **Viewport:** {}x{}", w, h);
                }
                if !cap.refs.is_empty() {
                    let _ = writeln!(md, "\n## Interactive @refs (top 25)");
                    for r in cap.refs.iter().take(25) {
                        let _ = writeln!(md, "- `@{} [{}] \"{}\"`", r.ref_id, r.role, r.name);
                    }
                }
            }
            if let Some(ResponsePayload::TelemetryList(events)) = con_resp.data {
                if !events.is_empty() {
                    let _ = writeln!(md, "\n## Console Logs");
                    for ev in events.iter().rev().take(15).rev() {
                        if let Ok(v) = serde_json::to_value(&ev.kind) {
                            let typ = v.get("type").and_then(Value::as_str).unwrap_or("log");
                            let msg = v.get("message").and_then(Value::as_str).unwrap_or("");
                            let _ = writeln!(md, "- `[{typ}]` {msg}");
                        }
                    }
                }
            }
            if let Some(ResponsePayload::TelemetryList(events)) = net_resp.data {
                if !events.is_empty() {
                    let _ = writeln!(md, "\n## Network Requests");
                    for ev in events.iter().rev().take(15).rev() {
                        if let Ok(v) = serde_json::to_value(&ev.kind) {
                            let method = v.get("method").and_then(Value::as_str).unwrap_or("GET");
                            let url = v.get("url").and_then(Value::as_str).unwrap_or("");
                            let status = v
                                .get("status")
                                .and_then(Value::as_i64)
                                .map(|s| s.to_string())
                                .or_else(|| {
                                    v.get("error_text")
                                        .and_then(Value::as_str)
                                        .map(|e| format!("FAIL ({e})"))
                                })
                                .unwrap_or_else(|| "-".to_string());
                            let _ = writeln!(md, "- `{method} {status}` {url}");
                        }
                    }
                }
            }

            let redacted_md = crate::trace_viewer::redact_ai_prompt_secrets(&md);
            write_json_resp(
                &mut stream,
                "200 OK",
                &json!({
                    "markdown": redacted_md,
                    "redacted": true,
                }),
            )
            .await?;
        }
        ("GET", "/api/frame") => {
            let Some(sid) = query.get("id") else {
                write_http_resp(&mut stream, "400 Bad Request", "text/plain", &[], b"missing id")
                    .await?;
                return Ok(());
            };
            if let Err(msg) = validate_session_id(sid) {
                write_http_resp(&mut stream, "400 Bad Request", "text/plain", &[], msg.as_bytes())
                    .await?;
                return Ok(());
            }

            let list_resp = send_command(paths, "default", Command::ListSessions, true).await?;
            let frame_opt = match list_resp.data {
                Some(ResponsePayload::Sessions(list)) => list
                    .into_iter()
                    .find(|s| s.session_id == *sid)
                    .and_then(|s| s.last_frame_path),
                _ => None,
            };

            let Some(frame_path) = frame_opt else {
                write_http_resp(&mut stream, "404 Not Found", "text/plain", &[], b"no frame").await?;
                return Ok(());
            };

            let canon_root = std::fs::canonicalize(&paths.frames_dir)
                .unwrap_or_else(|_| PathBuf::from(&paths.frames_dir));
            let Ok(canon_file) = std::fs::canonicalize(&frame_path) else {
                write_http_resp(&mut stream, "404 Not Found", "text/plain", &[], b"missing frame")
                    .await?;
                return Ok(());
            };
            if !canon_file.starts_with(&canon_root) {
                write_http_resp(&mut stream, "403 Forbidden", "text/plain", &[], b"invalid frame path")
                    .await?;
                return Ok(());
            }

            let bytes = std::fs::read(&canon_file)?;
            write_http_resp(
                &mut stream,
                "200 OK",
                "image/webp",
                &[("Cache-Control", "no-store")],
                &bytes,
            )
            .await?;
        }
        ("GET", "/api/console") => {
            let Some(sid) = query.get("id") else {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": "missing id" }))
                    .await?;
                return Ok(());
            };
            if let Err(msg) = validate_session_id(sid) {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
                return Ok(());
            }
            let con_resp = send_command(
                paths,
                sid,
                Command::GetConsole {
                    errors_only: false,
                    clear: false,
                    limit: 50,
                },
                true,
            )
            .await?;
            let events_val = match con_resp.data {
                Some(ResponsePayload::TelemetryList(ev)) => {
                    redact_json_strings(&serde_json::to_value(ev)?)
                }
                _ => json!([]),
            };
            write_json_resp(
                &mut stream,
                "200 OK",
                &json!({
                    "session_id": sid,
                    "events": events_val,
                    "redacted": true,
                }),
            )
            .await?;
        }
        ("GET", "/api/network") => {
            let Some(sid) = query.get("id") else {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": "missing id" }))
                    .await?;
                return Ok(());
            };
            if let Err(msg) = validate_session_id(sid) {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
                return Ok(());
            }
            let net_resp = send_command(
                paths,
                sid,
                Command::GetNetwork {
                    errors_only: false,
                    clear: false,
                    limit: 50,
                    since_seq: 0,
                    include_started: false,
                },
                true,
            )
            .await?;
            let events_val = match net_resp.data {
                Some(ResponsePayload::TelemetryList(ev)) => {
                    redact_json_strings(&serde_json::to_value(ev)?)
                }
                _ => json!([]),
            };
            write_json_resp(
                &mut stream,
                "200 OK",
                &json!({
                    "session_id": sid,
                    "events": events_val,
                    "redacted": true,
                }),
            )
            .await?;
        }
        ("POST", "/api/navigate") => {
            if let Err((status, msg)) = validate_post_origin_and_ctype(&headers, bound_port) {
                write_json_resp(&mut stream, status, &json!({ "error": msg })).await?;
                return Ok(());
            }
            let req: NavigateBody = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    write_json_resp(
                        &mut stream,
                        "400 Bad Request",
                        &json!({ "error": format!("invalid JSON: {e}") }),
                    )
                    .await?;
                    return Ok(());
                }
            };
            if let Err(msg) = validate_session_id(&req.id) {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
                return Ok(());
            }
            let safe_url = match validate_watch_navigate_url(&req.url) {
                Ok(u) => u,
                Err(msg) => {
                    write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg }))
                        .await?;
                    return Ok(());
                }
            };
            let resp = send_command(
                paths,
                &req.id,
                Command::Open(OpenOpts {
                    wait_until: None,
                    url: safe_url,
                    engine: None,
                    as_profile: None,
                    viewport: None,
                    snap: true,
                    strict_settle: false,
                    timeout_ms: Some(15_000),
                }),
                true,
            )
            .await?;
            let val = redact_json_strings(&serde_json::to_value(&resp)?);
            write_json_resp(&mut stream, "200 OK", &val).await?;
        }
        ("POST", "/api/press") => {
            if let Err((status, msg)) = validate_post_origin_and_ctype(&headers, bound_port) {
                write_json_resp(&mut stream, status, &json!({ "error": msg })).await?;
                return Ok(());
            }
            let req: PressBody = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    write_json_resp(
                        &mut stream,
                        "400 Bad Request",
                        &json!({ "error": format!("invalid JSON: {e}") }),
                    )
                    .await?;
                    return Ok(());
                }
            };
            if let Err(msg) = validate_session_id(&req.id) {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
                return Ok(());
            }
            let safe_key = match validate_watch_press_key(&req.key) {
                Ok(k) => k,
                Err(msg) => {
                    write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg }))
                        .await?;
                    return Ok(());
                }
            };
            let resp = send_command(
                paths,
                &req.id,
                Command::Press(PressOpts {
                    key: safe_key,
                    target: None,
                    snap: true,
                    strict_settle: false,
                    timeout_ms: None,
                    settle_mode: None,
                }),
                true,
            )
            .await?;
            let val = redact_json_strings(&serde_json::to_value(&resp)?);
            write_json_resp(&mut stream, "200 OK", &val).await?;
        }
        ("POST", "/api/pin") | ("POST", "/api/unpin") => {
            if let Err((status, msg)) = validate_post_origin_and_ctype(&headers, bound_port) {
                write_json_resp(&mut stream, status, &json!({ "error": msg })).await?;
                return Ok(());
            }
            let req: SessionIdBody = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    write_json_resp(
                        &mut stream,
                        "400 Bad Request",
                        &json!({ "error": format!("invalid JSON: {e}") }),
                    )
                    .await?;
                    return Ok(());
                }
            };
            if let Err(msg) = validate_session_id(&req.id) {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
                return Ok(());
            }
            let pinned = path == "/api/pin";
            let resp = send_command(paths, &req.id, Command::SetPinned { pinned }, true).await?;
            let val = serde_json::to_value(&resp)?;
            write_json_resp(&mut stream, "200 OK", &val).await?;
        }
        ("POST", "/api/export-test") => {
            if let Err((status, msg)) = validate_post_origin_and_ctype(&headers, bound_port) {
                write_json_resp(&mut stream, status, &json!({ "error": msg })).await?;
                return Ok(());
            }
            let req: ExportTestBody = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    write_json_resp(
                        &mut stream,
                        "400 Bad Request",
                        &json!({ "error": format!("invalid JSON: {e}") }),
                    )
                    .await?;
                    return Ok(());
                }
            };
            if let Err(msg) = validate_session_id(&req.id) {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
                return Ok(());
            }
            let resp = send_command(
                paths,
                &req.id,
                Command::ExportTest {
                    output_path: None,
                    test_name: req.name,
                    include_assertions: true,
                },
                true,
            )
            .await?;
            if resp.status != ResponseStatus::Ok {
                let err_msg = resp
                    .error
                    .map(|e| crate::trace_viewer::redact_ai_prompt_secrets(&e.message))
                    .unwrap_or_else(|| "export failed".to_string());
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": err_msg }))
                    .await?;
                return Ok(());
            }
            let (raw_spec, step_count) = match resp.data {
                Some(ResponsePayload::ExportedTest {
                    code, step_count, ..
                }) => (code, step_count),
                _ => (String::new(), 0),
            };
            let safe_spec = crate::trace_viewer::redact_ai_prompt_secrets(&raw_spec);
            write_json_resp(
                &mut stream,
                "200 OK",
                &json!({
                    "spec": safe_spec,
                    "step_count": step_count,
                    "redacted": true,
                }),
            )
            .await?;
        }
        ("POST", "/api/action") => {
            if let Err((status, msg)) = validate_post_origin_and_ctype(&headers, bound_port) {
                write_json_resp(&mut stream, status, &json!({ "error": msg })).await?;
                return Ok(());
            }

            let act: ActionBody = match serde_json::from_slice(&body) {
                Ok(a) => a,
                Err(e) => {
                    write_json_resp(
                        &mut stream,
                        "400 Bad Request",
                        &json!({ "error": format!("invalid JSON: {e}") }),
                    )
                    .await?;
                    return Ok(());
                }
            };
            if let Err(msg) = validate_session_id(&act.session_id) {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
                return Ok(());
            }

            let resp = dispatch_watch_action(paths, act).await?;
            let val = serde_json::to_value(&resp)?;
            write_json_resp(&mut stream, "200 OK", &val).await?;
        }
        _ => {
            write_http_resp(&mut stream, "404 Not Found", "text/plain", &[], b"not found").await?;
        }
    }

    Ok(())
}

async fn dispatch_watch_action(
    paths: &RuntimePaths,
    act: ActionBody,
) -> anyhow::Result<playright_protocol::RpcResponse> {
    let sid = act.session_id;
    let cmd = match act.action.as_str() {
        "open" => {
            let engine = match act.engine.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some("chromium") => Some(EngineKind::Chromium),
                Some("webkit") => Some(EngineKind::WebKit),
                Some("ios-safari" | "ios") => Some(EngineKind::IosSafari),
                Some(other) => anyhow::bail!("unsupported engine '{other}'"),
                None => None,
            };
            let as_profile = match act.as_profile.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(p) => {
                    if !is_valid_profile_name(p) {
                        anyhow::bail!("invalid profile name '{p}'");
                    }
                    Some(p.to_string())
                }
                None => None,
            };
            let raw_url = act
                .url
                .unwrap_or_else(|| "https://example.com".to_string());
            let safe_url = validate_watch_navigate_url(&raw_url)
                .map_err(|e| anyhow::anyhow!(e))?;
            Command::Open(OpenOpts {
                wait_until: None,
                url: safe_url,
                engine,
                as_profile,
                viewport: None,
                snap: true,
                strict_settle: false,
                timeout_ms: Some(15_000),
            })
        }
        "snap" => Command::Snap(SnapOpts {
            full_page: false,
            raw_only: false,
            cached: false,
            out_path: None,
        }),
        "click_at" => {
            let x = act.x.unwrap_or(0.0);
            let y = act.y.unwrap_or(0.0);
            let click_resp = send_command(
                paths,
                &sid,
                Command::MouseClickAt {
                    x,
                    y,
                    click_count: 1,
                    button: MouseButton::Left,
                },
                true,
            )
            .await?;
            if click_resp.status == ResponseStatus::Error {
                return Ok(click_resp);
            }
            Command::Snap(SnapOpts {
                full_page: false,
                raw_only: false,
                cached: false,
                out_path: None,
            })
        }
        "click_ref" => Command::Click(ClickOpts {
            target: act.target.unwrap_or_else(|| "@1".to_string()),
            button: MouseButton::Left,
            click_count: 1,
            force: false,
            snap: true,
            strict_settle: false,
            timeout_ms: None,
        }),
        "fill_ref" => Command::Fill(FillOpts {
            target: act.target.unwrap_or_else(|| "@1".to_string()),
            value: act.value.unwrap_or_default(),
            clear: true,
            snap: true,
            strict_settle: false,
            timeout_ms: None,
        }),
        "press" => Command::Press(PressOpts {
            key: act.key.unwrap_or_else(|| "Enter".to_string()),
            target: act.target,
            snap: true,
            strict_settle: false,
            timeout_ms: None,
            settle_mode: None,
        }),
        "do" => {
            let raw_steps = act.steps.unwrap_or_default();
            let mut parsed = Vec::with_capacity(raw_steps.len());
            for s in raw_steps {
                parsed.push(parse_batch_step(&s).map_err(|e| anyhow::anyhow!(e))?);
            }
            Command::BatchDo {
                steps: parsed,
                snap: true,
                strict_settle: false,
                timeout_ms: None,
            }
        }
        "pin" => Command::SetPinned { pinned: true },
        "unpin" => Command::SetPinned { pinned: false },
        "close" => Command::CloseSession {
            target_session: Some(sid.clone()),
            all: false,
        },
        "auth_save" => {
            let prof_name = act.name.unwrap_or_else(|| "default".to_string());
            if !is_valid_profile_name(&prof_name) {
                anyhow::bail!("invalid profile name '{prof_name}'");
            }
            Command::AuthSave { name: prof_name }
        }
        "export_test" => Command::ExportTest {
            output_path: None,
            test_name: act.test_name,
            include_assertions: true,
        },
        other => anyhow::bail!("unsupported watch action '{other}'"),
    };

    send_command(paths, &sid, cmd, true).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_html_contains_zero_inner_html() {
        assert!(!WATCH_HTML.contains("innerHTML"));
        assert!(!WATCH_HTML.contains("outerHTML"));
        assert!(!WATCH_HTML.contains("insertAdjacentHTML"));
        assert!(WATCH_HTML.contains("Copy Spec"));
        assert!(WATCH_HTML.contains("Copy Prompt for AI"));
        assert!(WATCH_HTML.contains("data-tab=\"console\""));
        assert!(WATCH_HTML.contains("data-tab=\"network\""));
        assert!(WATCH_HTML.contains("data-tab=\"export\""));
    }

    #[test]
    fn watch_host_header_guard_blocks_dns_rebinding() {
        let mut ok = HashMap::new();
        ok.insert("host".to_string(), "127.0.0.1:9325".to_string());
        assert!(crate::trace_viewer::is_allowed_host_header(&ok, "127.0.0.1", 9325));

        let mut evil = HashMap::new();
        evil.insert("host".to_string(), "evil.rebind.example:9325".to_string());
        assert!(!crate::trace_viewer::is_allowed_host_header(&evil, "127.0.0.1", 9325));
    }

    #[test]
    fn watch_url_and_key_validation_rejects_unsafe_schemes_and_bad_keys() {
        assert!(validate_watch_navigate_url("https://example.com/app").is_ok());
        assert!(validate_watch_navigate_url("http://127.0.0.1:3000/next").is_ok());
        assert!(validate_watch_navigate_url("javascript:alert(1)").is_err());
        assert!(validate_watch_navigate_url("file:///etc/passwd").is_err());
        assert!(validate_watch_navigate_url("data:text/html,<script>alert(1)</script>").is_err());
        assert!(validate_watch_navigate_url("https://example.com/\r\nX-Injected: 1").is_err());

        assert_eq!(validate_watch_press_key("Enter").unwrap(), "Enter");
        assert!(validate_watch_press_key("").is_err());
        assert!(validate_watch_press_key("   ").is_err());
        assert!(validate_watch_press_key(&"a".repeat(65)).is_err());
        assert!(validate_watch_press_key("Enter\n").is_err());
    }

    #[test]
    fn watch_csp_header_forbids_framing_and_external_scripts() {
        assert!(WATCH_CSP.contains("default-src 'self'"));
        assert!(WATCH_CSP.contains("frame-ancestors 'none'"));
        assert!(WATCH_CSP.contains("connect-src 'self'"));
    }

    #[test]
    fn watch_redacts_secrets_in_telemetry_json() {
        let secret = concat!("super", "secret123");
        let payload = json!([
            {
                "kind": {
                    "url": format!("https://app.example.com/cb?token={secret}"),
                    "message": format!("Authorization: Bearer {secret}")
                }
            }
        ]);
        let redacted = redact_json_strings(&payload);
        let serialized = serde_json::to_string(&redacted).unwrap();
        assert!(!serialized.contains(secret), "secret leaked: {serialized}");
        assert!(serialized.contains("[REDACTED]"));
    }
}
