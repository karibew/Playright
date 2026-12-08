use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use playright_daemon::config::RuntimePaths;
use playright_protocol::{
    parse_batch_step, validate_session_id, ClickOpts, Command, FillOpts, MouseButton, OpenOpts,
    PressOpts, ResponsePayload, ResponseStatus, SnapOpts,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::client::send_command;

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
  pre.log { margin: 0; font-size: 11.5px; color: #cbd5e1; white-space: pre-wrap; max-height: 150px; overflow: auto; }
  .err { color: #fca5a5; }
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
        <button onclick="exportSpec()">Export .spec.ts</button>
        <button class="danger" onclick="closeTargetSession()">Close Tab</button>
        <button onclick="closeModal()">Close View</button>
      </div>
    </div>
    <div class="stage-main">
      <div class="viewport-pane">
        <div style="display:flex;gap:8px">
          <input id="stage-url" class="mono" style="flex:1" placeholder="Navigate URL..." />
          <button class="primary" onclick="navStage()">Go</button>
          <input id="stage-key" class="mono" placeholder="Key (Enter)" style="width:105px" />
          <button onclick="sendKey()">Press</button>
        </div>
        <img id="stage-img" class="stage-img" alt="Live session frame" onclick="clickCanvas(event)" />
        <div class="mono" style="font-size:11.5px;color:var(--muted)" id="action-status">Click anywhere on the screenshot to send a remote pointer click.</div>
      </div>
      <div class="side-pane">
        <div class="box">
          <h4>Interactive @refs</h4>
          <div style="display:flex;gap:6px;margin-bottom:8px">
            <input id="batch-input" class="mono" style="flex:1" placeholder="do: fill @1 &quot;hi&quot; | click @2" />
            <button onclick="runBatch()">Run do</button>
          </div>
          <div class="ref-list" id="st-refs"></div>
        </div>
        <div class="box">
          <h4>Network (latest)</h4>
          <pre class="log" id="st-net"></pre>
        </div>
        <div class="box">
          <h4>Console</h4>
          <pre class="log" id="st-con"></pre>
        </div>
        <div class="box" id="export-box" style="display:none">
          <h4>Exported @playright/test Spec</h4>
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

async function api(path, opts = {}) {
  const headers = Object.assign({ "X-PlayRight-Token": TOKEN }, opts.headers || {});
  const res = await fetch(path, Object.assign({}, opts, { headers }));
  if (!res.ok) {
    const txt = await res.text();
    throw new Error(txt || ("HTTP " + res.status));
  }
  return await res.json();
}

function escapeHtml(s) {
  return String(s ?? "").replace(/&/g,"&amp;").replace(/</g,"&lt;").replace(/>/g,"&gt;").replace(/"/g,"&quot;");
}

async function refreshOverview() {
  try {
    currentOverview = await api("/api/overview");
    renderOverview();
    if (activeSession) await refreshStage();
  } catch (e) {
    console.error(e);
  }
}

function renderOverview() {
  const st = currentOverview.status || {};
  const rssMb = ((st.total_rss_bytes || 0) / (1024 * 1024)).toFixed(1);
  const chr = st.chromium_pid ? ("Chrome #" + st.chromium_pid) : "Chrome idle";
  const wk = st.webkit_pid ? ("WebKit #" + st.webkit_pid) : "WebKit idle";
  document.getElementById("stats-pills").innerHTML = [
    `<span class="pill"><strong>${rssMb} MB</strong> Total RSS</span>`,
    `<span class="pill"><strong style="color:#34d399">${st.hot_tabs || 0}</strong> HOT · <strong style="color:#93c5fd">${st.frozen_tabs || 0}</strong> FROZEN · <strong style="color:#c4b5fd">${st.cold_tabs || 0}</strong> COLD</span>`,
    `<span class="pill mono">${escapeHtml(chr)} | ${escapeHtml(wk)}</span>`,
    `<span class="pill">Vaults: <strong>${(currentOverview.profiles || []).length}</strong></span>`
  ].join("");

  const sel = document.getElementById("new-auth");
  const prevVal = sel.value;
  sel.innerHTML = `<option value="">No Auth Profile</option>` +
    (currentOverview.profiles || []).map(p => `<option value="${escapeHtml(p.name)}">--as ${escapeHtml(p.name)} (${p.cookie_count} cookies)</option>`).join("");
  if (prevVal) sel.value = prevVal;

  const grid = document.getElementById("session-grid");
  const sessions = currentOverview.sessions || [];
  if (!sessions.length) {
    grid.innerHTML = `<div class="box" style="grid-column:1/-1;text-align:center;color:var(--muted);padding:36px">No sessions active yet. Launch a session above or run <code>playright open &lt;url&gt;</code> in any agent terminal.</div>`;
    return;
  }

  const ts = Date.now();
  grid.innerHTML = sessions.map(s => {
    const badgeCls = "state-" + escapeHtml(s.state);
    const thumb = s.last_frame_path
      ? `<img src="/api/frame?id=${encodeURIComponent(s.session_id)}&t=${ts}" alt="${escapeHtml(s.session_id)}" />`
      : `<span>No frame captured yet</span>`;
    return `
      <div class="card" onclick="openStage('${escapeHtml(s.session_id)}')">
        <div class="card-head">
          <strong class="mono">${escapeHtml(s.session_id)}${s.pinned ? " [PIN]" : ""}</strong>
          <div style="display:flex;gap:6px;align-items:center">
            <span class="mono" style="font-size:11px;color:var(--muted)">${escapeHtml(s.engine)}</span>
            <span class="state-badge ${badgeCls}">${escapeHtml(s.state)}</span>
          </div>
        </div>
        <div class="thumb-wrap">${thumb}</div>
        <div class="card-body">
          <div class="url-line mono">${escapeHtml(s.url)}</div>
          <div style="display:flex;justify-content:space-between;font-size:11.5px">
            <span>idle ${s.idle_secs}s</span>
            <span>${s.auth_profile ? ("as=" + escapeHtml(s.auth_profile)) : "clean ctx"}</span>
          </div>
        </div>
      </div>
    `;
  }).join("");
}

async function openNewSession() {
  const sid = document.getElementById("new-sid").value.trim() || ("watch-" + Math.floor(Math.random() * 900 + 100));
  const url = document.getElementById("new-url").value.trim() || "https://example.com";
  const as_profile = document.getElementById("new-auth").value || null;
  await api("/api/action", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ session_id: sid, action: "open", url, as_profile })
  });
  await refreshOverview();
  openStage(sid);
}

async function openStage(sid) {
  activeSession = sid;
  document.getElementById("stage-modal").classList.add("open");
  document.getElementById("export-box").style.display = "none";
  await refreshStage();
}

function closeModal() {
  activeSession = null;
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
    const refs = (det.capsule && det.capsule.refs) ? det.capsule.refs : [];
    document.getElementById("st-refs").innerHTML = refs.length
      ? refs.slice(0, 40).map(r => `
        <div class="ref-row">
          <span class="mono" style="overflow:hidden;text-overflow:ellipsis;white-space:nowrap">
            <strong style="color:var(--emerald)">@${r.ref_id}</strong> [${escapeHtml(r.role)}] "${escapeHtml(r.name)}"
          </span>
          <button style="padding:2px 7px;font-size:11px" onclick="clickRef('@${r.ref_id}')">Click</button>
        </div>`).join("")
      : `<div class="mono" style="font-size:11.5px;color:var(--muted)">Run Live Snap to inspect @refs.</div>`;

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
      statusEl.innerHTML = `<span class="err">${escapeHtml(resp.error?.message || "Action failed")}</span>`;
    } else {
      statusEl.textContent = `Completed ${action} in ${resp.elapsed_ms || 0}ms.`;
    }
    await refreshOverview();
    return resp;
  } catch (e) {
    statusEl.innerHTML = `<span class="err">${escapeHtml(e.message)}</span>`;
  }
}

async function clickCanvas(ev) {
  const img = ev.currentTarget;
  if (!img.naturalWidth || !img.clientWidth) return;
  const x = Math.round(ev.offsetX * (img.naturalWidth / img.clientWidth));
  const y = Math.round(ev.offsetY * (img.naturalHeight / img.clientHeight));
  await act("click_at", { x, y });
}

async function clickRef(target) { await act("click_ref", { target }); }
async function navStage() { await act("open", { url: document.getElementById("stage-url").value.trim() }); }
async function sendKey() { await act("press", { key: document.getElementById("stage-key").value.trim() || "Enter" }); }
async function togglePin() { await act(activePinned ? "unpin" : "pin"); }
async function closeTargetSession() { await act("close"); closeModal(); }
async function saveAuthPrompt() {
  const name = prompt("Auth Vault profile name (e.g. admin):");
  if (name && name.trim()) await act("auth_save", { name: name.trim() });
}
async function runBatch() {
  const raw = document.getElementById("batch-input").value.trim();
  if (!raw) return;
  const steps = raw.split("|").map(s => s.trim()).filter(Boolean);
  await act("do", { steps });
}
async function exportSpec() {
  const resp = await act("export_test", { test_name: "mission control flow" });
  if (resp && resp.data && resp.data.payload) {
    document.getElementById("export-box").style.display = "block";
    document.getElementById("st-export").textContent = resp.data.payload.code || "";
  }
}

refreshOverview();
setInterval(() => {
  if (document.getElementById("auto-poll").checked) refreshOverview();
}, 2000);
</script>
</body>
</html>
"##;

#[derive(Debug, Deserialize)]
struct ActionBody {
    session_id: String,
    action: String,
    #[serde(default)]
    url: Option<String>,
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
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                let p = Arc::clone(&paths);
                let tok = Arc::clone(&token);
                tokio::spawn(async move {
                    let _ = handle_http(stream, &p, &tok).await;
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

async fn read_http_request(
    stream: &mut TcpStream,
) -> anyhow::Result<Option<(String, String, HashMap<String, String>, Vec<u8>)>> {
    let mut raw = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            if raw.is_empty() {
                return Ok(None);
            }
            anyhow::bail!("unexpected EOF while reading HTTP headers");
        }
        raw.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_double_crlf(&raw) {
            header_end = pos;
            break;
        }
        if raw.len() > 64 * 1024 {
            anyhow::bail!("HTTP header too large");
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

    let content_len: usize = headers
        .get("content-length")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0)
        .min(2 * 1024 * 1024);

    let mut body = raw[(header_end + 4)..].to_vec();
    while body.len() < content_len {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_len);

    Ok(Some((method, target, headers, body)))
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

fn has_valid_api_auth(headers: &HashMap<String, String>, token: &str) -> bool {
    if headers
        .get("x-playright-token")
        .map(|s| s == token)
        .unwrap_or(false)
    {
        return true;
    }
    extract_cookie(headers, "pr_watch_tok")
        .map(|s| s == token)
        .unwrap_or(false)
}

async fn write_http_resp(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> anyhow::Result<()> {
    let mut hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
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
) -> anyhow::Result<()> {
    let Some((method, target, headers, body)) = read_http_request(&mut stream).await? else {
        return Ok(());
    };
    let (path, raw_query) = target.split_once('?').unwrap_or((target.as_str(), ""));
    let query = parse_query_params(raw_query);

    if method == "GET" && path == "/" {
        let qtok = query.get("token").map(String::as_str);
        let ctok = extract_cookie(&headers, "pr_watch_tok");
        let authed = qtok == Some(token) || ctok.as_deref() == Some(token);
        if !authed {
            write_http_resp(
                &mut stream,
                "403 Forbidden",
                "text/plain; charset=utf-8",
                &[],
                b"Forbidden: open PlayRight Mission Control via the tokenized URL printed in your terminal.",
            )
            .await?;
            return Ok(());
        }
        let html = WATCH_HTML.replace("__PR_TOKEN__", token);
        let cookie_hdr = format!("pr_watch_tok={token}; Path=/; HttpOnly; SameSite=Strict");
        write_http_resp(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            &[("Set-Cookie", &cookie_hdr)],
            html.as_bytes(),
        )
        .await?;
        return Ok(());
    }

    if !has_valid_api_auth(&headers, token) {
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
                },
                true,
            )
            .await?;

            let console_val = match con_resp.data {
                Some(ResponsePayload::TelemetryList(ev)) => serde_json::to_value(ev)?,
                _ => json!([]),
            };
            let network_val = match net_resp.data {
                Some(ResponsePayload::TelemetryList(ev)) => serde_json::to_value(ev)?,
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
        ("POST", "/api/action") => {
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
        "open" => Command::Open(OpenOpts {
            url: act.url.unwrap_or_else(|| "https://example.com".to_string()),
            engine: None,
            as_profile: act.as_profile.filter(|s| !s.trim().is_empty()),
            viewport: None,
            snap: true,
            strict_settle: false,
            timeout_ms: Some(15_000),
        }),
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
        "auth_save" => Command::AuthSave {
            name: act.name.unwrap_or_else(|| "default".to_string()),
        },
        "export_test" => Command::ExportTest {
            output_path: None,
            test_name: act.test_name,
            include_assertions: true,
        },
        other => anyhow::bail!("unsupported watch action '{other}'"),
    };

    send_command(paths, &sid, cmd, true).await
}
