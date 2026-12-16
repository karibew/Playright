use std::collections::BTreeMap;
use std::io;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use playright_daemon::config::RuntimePaths;
use playright_protocol::{
    parse_batch_step, BatchStep, ClickOpts, Command, EngineKind, EvalOpts, FillOpts, MouseButton,
    OpenOpts, PressOpts, ResponsePayload, ResponseStatus, RpcResponse, SnapOpts,
    TelemetryEventKind, TypeOpts, ViewportConfig, WaitOpts,
};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::client::{send_command, send_command_no_retry};
use crate::explore_cmd::{parse_explore_audit_gates, validate_http_url};
use crate::format::{format_response_human, redact_url_secrets};
use crate::trace_viewer::redact_ai_prompt_secrets;

/// Maximum number of steps allowed in a single `browser_batch` MCP tool call.
pub const MAX_MCP_BATCH_STEPS: usize = 32;

/// Maximum timeout (ms) allowed for `browser_wait_for`.
pub const MAX_MCP_WAIT_TIMEOUT_MS: u64 = 30_000;

const MCP_AUDIT_PROBE_EXPRESSION: &str = r#"(() => {
  const lang = (document.documentElement.getAttribute('lang') || '').trim();
  const title = (document.title || '').trim();
  const missingMain = !document.querySelector('main, [role="main"]');
  const missingH1 = !document.querySelector('h1');
  let unnamedButtons = 0;
  for (const b of Array.from(document.querySelectorAll('button, [role="button"]'))) {
    const lbl = (b.getAttribute('aria-label') || b.getAttribute('title') || b.textContent || '').trim();
    if (!lbl) unnamedButtons++;
  }
  let missingImgAlt = 0;
  for (const img of Array.from(document.querySelectorAll('img'))) {
    const role = (img.getAttribute('role') || '').trim();
    if (role === 'presentation' || role === 'none') continue;
    if (!img.hasAttribute('alt') && !(img.getAttribute('aria-label') || '').trim()) missingImgAlt++;
  }
  let unlabeledInputs = 0;
  for (const inp of Array.from(document.querySelectorAll('input:not([type="hidden"]), select, textarea'))) {
    const id = inp.getAttribute('id');
    const hasFor = id ? Boolean(document.querySelector(`label[for="${CSS.escape(id)}"]`)) : false;
    const hasWrap = Boolean(inp.closest('label'));
    const hasAria = Boolean((inp.getAttribute('aria-label') || inp.getAttribute('aria-labelledby') || '').trim());
    if (!hasFor && !hasWrap && !hasAria) unlabeledInputs++;
  }

  const nav = performance.getEntriesByType('navigation')[0];
  const loadMs = nav && nav.loadEventEnd > 0 ? Math.round(nav.loadEventEnd) : null;
  const ttfbMs = nav && nav.responseStart > 0 ? Math.round(nav.responseStart) : null;
  const domNodes = document.getElementsByTagName('*').length;
  let transferBytes = 0;
  for (const r of performance.getEntriesByType('resource')) {
    if (typeof r.transferSize === 'number' && r.transferSize > 0) transferBytes += r.transferSize;
  }

  let mixedContentCount = 0;
  if (window.location.protocol === 'https:') {
    for (const el of Array.from(document.querySelectorAll('img[src], script[src], link[href], iframe[src]'))) {
      const u = (el.getAttribute('src') || el.getAttribute('href') || '').trim().toLowerCase();
      if (u.startsWith('http://')) mixedContentCount++;
    }
  }
  let unsafeTargetBlank = 0;
  for (const a of Array.from(document.querySelectorAll('a[target="_blank"]'))) {
    const rel = (a.getAttribute('rel') || '').toLowerCase();
    if (!rel.includes('noopener') && !rel.includes('noreferrer')) unsafeTargetBlank++;
  }
  const passwordOverHttp = window.location.protocol === 'http:'
    && window.location.hostname !== 'localhost'
    && window.location.hostname !== '127.0.0.1'
    && Boolean(document.querySelector('input[type="password"]'));
  const secretStorageKeys = [];
  const secretKeyRe = /(token|secret|password|apikey|api_key|jwt|bearer|auth)/i;
  for (const getStore of [() => window.localStorage, () => window.sessionStorage]) {
    try {
      const store = getStore();
      if (!store) continue;
      for (let i = 0; i < store.length; i++) {
        const k = store.key(i);
        if (k && secretKeyRe.test(k) && secretStorageKeys.length < 10) {
          secretStorageKeys.push(k.slice(0, 64));
        }
      }
    } catch {}
  }

  return {
    url: window.location.href,
    title,
    a11y: { missingLang: !lang, missingTitle: !title, missingMain, missingH1, unnamedButtons, missingImgAlt, unlabeledInputs },
    perf: { loadMs, ttfbMs, domNodes, transferBytes },
    security: { mixedContentCount, unsafeTargetBlank, passwordOverHttp, secretStorageKeys }
  };
})()"#;

/// Supported MCP protocol versions, newest first.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-03-26", "2024-11-05"];
pub const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";

/// Maximum concurrent isolated browser sessions owned by a single MCP server instance.
pub const MAX_CONCURRENT_SESSIONS: usize = 32;

/// Maximum open tabs allowed inside a single MCP session.
pub const MAX_TABS_PER_SESSION: usize = 16;

/// Maximum JSON-RPC request line size on stdin (4 MiB) to prevent unbounded memory growth.
pub const MAX_STDIN_LINE_BYTES: usize = 4 * 1024 * 1024;

const DEFAULT_SESSION_NAME: &str = "default";
const INITIAL_TAB_ID: &str = "tab-1";
const SHUTDOWN_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const SHUTDOWN_TOTAL_BUDGET: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Default)]
pub struct McpServerConfig {
    pub default_engine: Option<EngineKind>,
    pub headed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ManagedTab {
    tab_id: String,
    daemon_session_id: String,
    url: String,
    title: String,
    is_root: bool,
}

#[derive(Debug, Clone)]
struct ManagedSession {
    name: String,
    engine: Option<EngineKind>,
    viewport: Option<ViewportConfig>,
    headless: bool,
    root_daemon_session: String,
    tabs: Vec<ManagedTab>,
    active_tab_id: String,
    next_tab_num: u64,
    initialized_in_daemon: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CreatedSession {
    name: String,
    tab_id: String,
    daemon_session_id: String,
    engine: Option<EngineKind>,
    headless: bool,
}

#[derive(Debug, Clone)]
struct ResolvedTarget {
    session_name: String,
    tab_id: String,
    daemon_session_id: String,
    engine: Option<EngineKind>,
    viewport: Option<ViewportConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RemovedTab {
    daemon_session_id: String,
    session_closed: bool,
    next_active_tab_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct SessionListItem {
    session: String,
    engine: String,
    headless: bool,
    tab_count: usize,
    active_tab_id: String,
    current_url: String,
    tabs: Vec<TabListItem>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct TabListItem {
    tab_id: String,
    url: String,
    title: String,
    active: bool,
}

#[derive(Debug)]
struct SessionManager {
    sessions: BTreeMap<String, ManagedSession>,
    max_sessions: usize,
    max_tabs_per_session: usize,
    default_engine: Option<EngineKind>,
    headed: bool,
    prefix: String,
    next_session_seq: u64,
}

impl SessionManager {
    fn new(config: McpServerConfig) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| (d.as_nanos() & 0xffff) as u16)
            .unwrap_or(0);
        let prefix = format!("mcp-{:x}-{nonce:04x}", std::process::id());
        Self {
            sessions: BTreeMap::new(),
            max_sessions: MAX_CONCURRENT_SESSIONS,
            max_tabs_per_session: MAX_TABS_PER_SESSION,
            default_engine: config.default_engine,
            headed: config.headed,
            prefix,
            next_session_seq: 1,
        }
    }

    #[cfg(test)]
    fn with_limits(config: McpServerConfig, max_sessions: usize, max_tabs_per_session: usize) -> Self {
        let mut mgr = Self::new(config);
        mgr.max_sessions = max_sessions;
        mgr.max_tabs_per_session = max_tabs_per_session;
        mgr
    }

    fn allocate_daemon_session_id(&mut self, logical_name: &str) -> String {
        let seq = self.next_session_seq;
        self.next_session_seq += 1;
        let sanitized: String = logical_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                    c
                } else {
                    '-'
                }
            })
            .take(24)
            .collect();
        let suffix = sanitized.trim_matches('-');
        let mut id = if suffix.is_empty() {
            format!("{}-s{seq}", self.prefix)
        } else {
            format!("{}-s{seq}-{suffix}", self.prefix)
        };
        if id.len() > 64 {
            id.truncate(64);
        }
        id
    }

    fn generate_opaque_session_name(&self) -> String {
        let mut seq = self.next_session_seq;
        loop {
            let candidate = format!("sess-{seq:04x}");
            if !self.sessions.contains_key(&candidate) {
                return candidate;
            }
            seq += 1;
        }
    }

    fn create_session(
        &mut self,
        name: Option<&str>,
        engine: Option<EngineKind>,
        viewport: Option<ViewportConfig>,
        headless: Option<bool>,
    ) -> anyhow::Result<CreatedSession> {
        if self.sessions.len() >= self.max_sessions {
            anyhow::bail!(
                "session limit reached (max {} concurrent sessions); close an existing session with browser_session_close first",
                self.max_sessions
            );
        }

        let logical_name = match name.map(str::trim).filter(|s| !s.is_empty()) {
            Some(explicit) => {
                validate_logical_session_name(explicit)?;
                if self.sessions.contains_key(explicit) {
                    anyhow::bail!("session '{explicit}' already exists");
                }
                explicit.to_string()
            }
            None => self.generate_opaque_session_name(),
        };

        let effective_engine = engine.or(self.default_engine);
        let effective_headless = !self.headed;
        if let Some(requested_headless) = headless.filter(|&req| req != effective_headless) {
            anyhow::bail!(
                "requested headless={requested_headless} conflicts with MCP server mode (headless={effective_headless}); restart `playright mcp` {} `--headed`",
                if requested_headless { "without" } else { "with" }
            );
        }
        let daemon_session_id = self.allocate_daemon_session_id(&logical_name);

        let initial_tab = ManagedTab {
            tab_id: INITIAL_TAB_ID.to_string(),
            daemon_session_id: daemon_session_id.clone(),
            url: "about:blank".to_string(),
            title: String::new(),
            is_root: true,
        };

        let managed = ManagedSession {
            name: logical_name.clone(),
            engine: effective_engine,
            viewport,
            headless: effective_headless,
            root_daemon_session: daemon_session_id.clone(),
            tabs: vec![initial_tab],
            active_tab_id: INITIAL_TAB_ID.to_string(),
            next_tab_num: 2,
            initialized_in_daemon: false,
        };

        self.sessions.insert(logical_name.clone(), managed);

        Ok(CreatedSession {
            name: logical_name,
            tab_id: INITIAL_TAB_ID.to_string(),
            daemon_session_id,
            engine: effective_engine,
            headless: effective_headless,
        })
    }

    fn ensure_session_name(&mut self, session: Option<&str>) -> anyhow::Result<String> {
        let requested = session
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_SESSION_NAME);

        if self.sessions.contains_key(requested) {
            return Ok(requested.to_string());
        }

        if requested == DEFAULT_SESSION_NAME {
            let created = self.create_session(Some(DEFAULT_SESSION_NAME), None, None, None)?;
            return Ok(created.name);
        }

        anyhow::bail!(
            "session '{requested}' not found; create it first with browser_session_create"
        )
    }

    fn resolve_target(
        &mut self,
        session: Option<&str>,
        tab_id: Option<&str>,
    ) -> anyhow::Result<ResolvedTarget> {
        let session_name = self.ensure_session_name(session)?;
        let entry = self
            .sessions
            .get(&session_name)
            .ok_or_else(|| anyhow::anyhow!("session '{session_name}' not found"))?;

        let target_tab_id = tab_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&entry.active_tab_id);

        let tab = entry
            .tabs
            .iter()
            .find(|t| t.tab_id == target_tab_id)
            .ok_or_else(|| {
                anyhow::anyhow!("tab '{target_tab_id}' not found in session '{session_name}'")
            })?;

        Ok(ResolvedTarget {
            session_name,
            tab_id: tab.tab_id.clone(),
            daemon_session_id: tab.daemon_session_id.clone(),
            engine: entry.engine,
            viewport: entry.viewport.clone(),
        })
    }

    fn root_init_info(&self, session_name: &str) -> anyhow::Result<(String, Option<EngineKind>, Option<ViewportConfig>, bool)> {
        let entry = self
            .sessions
            .get(session_name)
            .ok_or_else(|| anyhow::anyhow!("session '{session_name}' not found"))?;
        Ok((
            entry.root_daemon_session.clone(),
            entry.engine,
            entry.viewport.clone(),
            entry.initialized_in_daemon,
        ))
    }

    fn mark_initialized(&mut self, session_name: &str) {
        if let Some(entry) = self.sessions.get_mut(session_name) {
            entry.initialized_in_daemon = true;
        }
    }

    fn ensure_can_add_tab(&self, session_name: &str) -> anyhow::Result<()> {
        let entry = self
            .sessions
            .get(session_name)
            .ok_or_else(|| anyhow::anyhow!("session '{session_name}' not found"))?;
        if entry.tabs.len() >= self.max_tabs_per_session {
            anyhow::bail!(
                "tab limit reached for session '{session_name}' (max {} open tabs per session); close a tab with browser_tab_close first",
                self.max_tabs_per_session
            );
        }
        Ok(())
    }

    fn add_tab(
        &mut self,
        session_name: &str,
        daemon_session_id: String,
        url: String,
        title: String,
    ) -> anyhow::Result<ManagedTab> {
        self.ensure_can_add_tab(session_name)?;
        let entry = self
            .sessions
            .get_mut(session_name)
            .ok_or_else(|| anyhow::anyhow!("session '{session_name}' not found"))?;
        let tab_num = entry.next_tab_num;
        entry.next_tab_num += 1;
        let tab_id = format!("tab-{tab_num}");
        let tab = ManagedTab {
            tab_id: tab_id.clone(),
            daemon_session_id,
            url,
            title,
            is_root: false,
        };
        entry.tabs.push(tab.clone());
        entry.active_tab_id = tab_id;
        entry.initialized_in_daemon = true;
        Ok(tab)
    }

    fn select_tab(&mut self, session_name: &str, tab_id: &str) -> anyhow::Result<ManagedTab> {
        let entry = self
            .sessions
            .get_mut(session_name)
            .ok_or_else(|| anyhow::anyhow!("session '{session_name}' not found"))?;
        let tab = entry
            .tabs
            .iter()
            .find(|t| t.tab_id == tab_id)
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!("tab '{tab_id}' not found in session '{session_name}'")
            })?;
        entry.active_tab_id = tab.tab_id.clone();
        Ok(tab)
    }

    fn remove_tab(&mut self, session_name: &str, tab_id: &str) -> anyhow::Result<RemovedTab> {
        let entry = self
            .sessions
            .get_mut(session_name)
            .ok_or_else(|| anyhow::anyhow!("session '{session_name}' not found"))?;
        let pos = entry
            .tabs
            .iter()
            .position(|t| t.tab_id == tab_id)
            .ok_or_else(|| {
                anyhow::anyhow!("tab '{tab_id}' not found in session '{session_name}'")
            })?;
        // In playrightd, closing the root session recursively closes all child pages and
        // disposes the shared BrowserContext, so refuse closing root while siblings exist.
        if entry.tabs[pos].is_root && entry.tabs.len() > 1 {
            anyhow::bail!(
                "cannot close root tab '{tab_id}' in session '{session_name}' while {} sibling tab(s) remain open; close child tabs first or call browser_session_close",
                entry.tabs.len() - 1
            );
        }
        let removed = entry.tabs.remove(pos);

        if entry.tabs.is_empty() {
            self.sessions.remove(session_name);
            return Ok(RemovedTab {
                daemon_session_id: removed.daemon_session_id,
                session_closed: true,
                next_active_tab_id: None,
            });
        }

        if entry.active_tab_id == tab_id {
            if let Some(next) = entry.tabs.last() {
                entry.active_tab_id = next.tab_id.clone();
            }
        }

        let next_active = Some(entry.active_tab_id.clone());
        Ok(RemovedTab {
            daemon_session_id: removed.daemon_session_id,
            session_closed: false,
            next_active_tab_id: next_active,
        })
    }

    fn remove_session(&mut self, session_name: &str) -> anyhow::Result<Vec<String>> {
        let entry = self
            .sessions
            .remove(session_name)
            .ok_or_else(|| anyhow::anyhow!("session '{session_name}' not found"))?;
        Ok(ordered_daemon_ids_for_close(&entry))
    }

    fn drain_all_daemon_sessions(&mut self) -> Vec<String> {
        let sessions = std::mem::take(&mut self.sessions);
        let mut ids = Vec::new();
        for (_, entry) in sessions {
            ids.extend(ordered_daemon_ids_for_close(&entry));
        }
        ids
    }

    fn update_tab_metadata(
        &mut self,
        session_name: &str,
        tab_id: &str,
        url: Option<&str>,
        title: Option<&str>,
    ) {
        if let Some(entry) = self.sessions.get_mut(session_name) {
            entry.initialized_in_daemon = true;
            if let Some(tab) = entry.tabs.iter_mut().find(|t| t.tab_id == tab_id) {
                if let Some(u) = url.filter(|s| !s.is_empty()) {
                    tab.url = u.to_string();
                }
                if let Some(t) = title {
                    tab.title = t.to_string();
                }
            }
        }
    }

    fn list_sessions(&self, show_secrets: bool) -> Vec<SessionListItem> {
        self.sessions
            .values()
            .map(|entry| {
                let tabs: Vec<TabListItem> = entry
                    .tabs
                    .iter()
                    .map(|t| TabListItem {
                        tab_id: t.tab_id.clone(),
                        url: maybe_redact_url(&t.url, show_secrets),
                        title: t.title.clone(),
                        active: t.tab_id == entry.active_tab_id,
                    })
                    .collect();
                let current_url = entry
                    .tabs
                    .iter()
                    .find(|t| t.tab_id == entry.active_tab_id)
                    .map(|t| maybe_redact_url(&t.url, show_secrets))
                    .unwrap_or_else(|| "about:blank".to_string());
                SessionListItem {
                    session: entry.name.clone(),
                    engine: entry
                        .engine
                        .unwrap_or(EngineKind::Chromium)
                        .to_string(),
                    headless: entry.headless,
                    tab_count: tabs.len(),
                    active_tab_id: entry.active_tab_id.clone(),
                    current_url,
                    tabs,
                }
            })
            .collect()
    }

    fn list_tabs(&self, session_name: &str, show_secrets: bool) -> anyhow::Result<Vec<TabListItem>> {
        let entry = self
            .sessions
            .get(session_name)
            .ok_or_else(|| anyhow::anyhow!("session '{session_name}' not found"))?;
        Ok(entry
            .tabs
            .iter()
            .map(|t| TabListItem {
                tab_id: t.tab_id.clone(),
                url: maybe_redact_url(&t.url, show_secrets),
                title: t.title.clone(),
                active: t.tab_id == entry.active_tab_id,
            })
            .collect())
    }
}

fn ordered_daemon_ids_for_close(entry: &ManagedSession) -> Vec<String> {
    // Close child tabs before the root context tab.
    let mut ids = Vec::with_capacity(entry.tabs.len());
    for tab in &entry.tabs {
        if !tab.is_root {
            ids.push(tab.daemon_session_id.clone());
        }
    }
    for tab in &entry.tabs {
        if tab.is_root {
            ids.push(tab.daemon_session_id.clone());
        }
    }
    ids
}

fn validate_logical_session_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() || name.len() > 64 {
        anyhow::bail!("session name must be 1..=64 characters");
    }
    if name == "." || name == ".." || name.contains("..") {
        anyhow::bail!("invalid session name '{name}': '..' is not allowed");
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        anyhow::bail!(
            "invalid session name '{name}': only ASCII letters, digits, '.', '_', and '-' are allowed"
        );
    }
    Ok(())
}

fn maybe_redact_url(url: &str, show_secrets: bool) -> String {
    if show_secrets {
        url.to_string()
    } else {
        redact_url_secrets(url)
    }
}

fn mcp_show_secrets() -> bool {
    std::env::var("PLAYRIGHT_MCP_SHOW_SECRETS")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

#[derive(Debug, PartialEq, Eq)]
enum BoundedLine {
    Eof,
    Line(String),
    TooLong,
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<BoundedLine> {
    let mut collected = Vec::new();
    let mut overflowed = false;

    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            if overflowed {
                return Ok(BoundedLine::TooLong);
            }
            if collected.is_empty() {
                return Ok(BoundedLine::Eof);
            }
            if collected.last() == Some(&b'\r') {
                collected.pop();
            }
            let s = String::from_utf8(collected)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            return Ok(BoundedLine::Line(s));
        }

        if let Some(newline_pos) = buf.iter().position(|&b| b == b'\n') {
            let chunk = &buf[..newline_pos];
            if !overflowed {
                if collected.len().saturating_add(chunk.len()) > max_bytes {
                    overflowed = true;
                    collected.clear();
                } else {
                    collected.extend_from_slice(chunk);
                }
            }
            reader.consume(newline_pos + 1);

            if overflowed {
                return Ok(BoundedLine::TooLong);
            }
            if collected.last() == Some(&b'\r') {
                collected.pop();
            }
            let s = String::from_utf8(collected)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            return Ok(BoundedLine::Line(s));
        }

        let len = buf.len();
        if !overflowed {
            if collected.len().saturating_add(len) > max_bytes {
                overflowed = true;
                collected.clear();
            } else {
                collected.extend_from_slice(buf);
            }
        }
        reader.consume(len);
    }
}

pub async fn run_mcp_stdio(paths: RuntimePaths, config: McpServerConfig) -> anyhow::Result<()> {
    let stdin = tokio::io::stdin();
    let mut reader = BufReader::new(stdin);
    let mut stdout = tokio::io::stdout();
    let mut sessions = SessionManager::new(config);

    let loop_res: anyhow::Result<()> = async {
        loop {
            match read_bounded_line(&mut reader, MAX_STDIN_LINE_BYTES).await {
                Ok(BoundedLine::Eof) => break,
                Ok(BoundedLine::TooLong) => {
                    let err = jsonrpc_error(
                        Value::Null,
                        -32600,
                        format!(
                            "Invalid Request: line exceeds maximum size of {MAX_STDIN_LINE_BYTES} bytes"
                        ),
                    );
                    write_jsonrpc_line(&mut stdout, &err).await?;
                }
                Ok(BoundedLine::Line(line)) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let req = match serde_json::from_str::<Value>(trimmed) {
                        Ok(v) => v,
                        Err(e) => {
                            let err = jsonrpc_error(
                                Value::Null,
                                -32700,
                                format!("Parse error: {e}"),
                            );
                            write_jsonrpc_line(&mut stdout, &err).await?;
                            continue;
                        }
                    };
                    if let Some(resp) =
                        dispatch_jsonrpc_request(&paths, &mut sessions, &req).await
                    {
                        write_jsonrpc_line(&mut stdout, &resp).await?;
                    }
                }
                Err(e) => {
                    eprintln!("[playright mcp] stdin read error: {e}");
                    break;
                }
            }
        }
        Ok(())
    }
    .await;

    // Always clean up all sessions owned by this MCP server on EOF / shutdown.
    cleanup_all_sessions(&paths, &mut sessions).await;
    loop_res
}

async fn write_jsonrpc_line<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    payload: &Value,
) -> anyhow::Result<()> {
    let serialized = serde_json::to_string(payload)?;
    writer.write_all(serialized.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

async fn cleanup_all_sessions(paths: &RuntimePaths, sessions: &mut SessionManager) {
    let daemon_ids = sessions.drain_all_daemon_sessions();
    if daemon_ids.is_empty() {
        return;
    }
    let deadline = tokio::time::Instant::now() + SHUTDOWN_TOTAL_BUDGET;
    for daemon_sid in daemon_ids {
        let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        let step_timeout = remaining.min(SHUTDOWN_CLOSE_TIMEOUT);
        match tokio::time::timeout(
            step_timeout,
            send_command_no_retry(
                paths,
                &daemon_sid,
                Command::CloseSession {
                    target_session: Some(daemon_sid.clone()),
                    all: false,
                },
                false,
            ),
        )
        .await
        {
            Ok(Ok(_)) => {}
            // Daemon is unreachable, stopped, or hung — short-circuit remaining closes.
            Ok(Err(_)) | Err(_) => break,
        }
    }
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into()
        }
    })
}

fn negotiate_protocol_version(requested: Option<&str>) -> &'static str {
    if let Some(req) = requested {
        for &supported in SUPPORTED_PROTOCOL_VERSIONS {
            if req == supported {
                return supported;
            }
        }
    }
    DEFAULT_PROTOCOL_VERSION
}

enum ControlDispatch {
    Ignore,
    Respond(Value),
    CallTool {
        id: Value,
        name: String,
        arguments: Value,
    },
}

fn classify_jsonrpc_request(req: &Value) -> ControlDispatch {
    let Some(obj) = req.as_object() else {
        return ControlDispatch::Respond(jsonrpc_error(
            Value::Null,
            -32600,
            "Invalid Request: JSON-RPC message must be an object",
        ));
    };

    let id = match obj.get("id") {
        None => None,
        Some(v @ (Value::Null | Value::Number(_) | Value::String(_))) => Some(v.clone()),
        Some(_) => {
            return ControlDispatch::Respond(jsonrpc_error(
                Value::Null,
                -32600,
                "Invalid Request: 'id' must be a string, number, or null",
            ));
        }
    };
    let method = match obj.get("method").and_then(Value::as_str) {
        Some(m) => m,
        None => {
            if let Some(req_id) = id {
                return ControlDispatch::Respond(jsonrpc_error(
                    req_id,
                    -32600,
                    "Invalid Request: missing 'method'",
                ));
            }
            return ControlDispatch::Ignore;
        }
    };

    // JSON-RPC notifications have no `id` or use the MCP `notifications/*` namespace.
    if id.is_none() || method.starts_with("notifications/") {
        return ControlDispatch::Ignore;
    }
    let id = id.unwrap();

    match method {
        "initialize" => {
            let requested_version = obj
                .get("params")
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str);
            let version = negotiate_protocol_version(requested_version);
            ControlDispatch::Respond(jsonrpc_ok(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {
                        "tools": {
                            "listChanged": false
                        }
                    },
                    "serverInfo": {
                        "name": "playright",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            ))
        }
        "ping" => ControlDispatch::Respond(jsonrpc_ok(id, json!({}))),
        "tools/list" => ControlDispatch::Respond(jsonrpc_ok(
            id,
            json!({ "tools": tool_definitions() }),
        )),
        "tools/call" => {
            let Some(params) = obj.get("params").and_then(Value::as_object) else {
                return ControlDispatch::Respond(jsonrpc_error(
                    id,
                    -32602,
                    "Invalid params: expected object",
                ));
            };
            let Some(name) = params
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return ControlDispatch::Respond(jsonrpc_error(
                    id,
                    -32602,
                    "Invalid params: missing non-empty tool 'name'",
                ));
            };
            let arguments = match params.get("arguments") {
                None | Some(Value::Null) => json!({}),
                Some(v) if v.is_object() => v.clone(),
                Some(_) => {
                    return ControlDispatch::Respond(jsonrpc_error(
                        id,
                        -32602,
                        "Invalid params: 'arguments' must be an object",
                    ));
                }
            };
            ControlDispatch::CallTool {
                id,
                name: name.to_string(),
                arguments,
            }
        }
        other => ControlDispatch::Respond(jsonrpc_error(
            id,
            -32601,
            format!("Method not found: {other}"),
        )),
    }
}

async fn dispatch_jsonrpc_request(
    paths: &RuntimePaths,
    sessions: &mut SessionManager,
    req: &Value,
) -> Option<Value> {
    match classify_jsonrpc_request(req) {
        ControlDispatch::Ignore => None,
        ControlDispatch::Respond(resp) => Some(resp),
        ControlDispatch::CallTool {
            id,
            name,
            arguments,
        } => match handle_tool_call(paths, sessions, &name, &arguments).await {
            Ok(content) => Some(jsonrpc_ok(id, json!({ "content": content }))),
            Err(e) => Some(jsonrpc_ok(
                id,
                json!({
                    "isError": true,
                    "content": [{ "type": "text", "text": e.to_string() }]
                }),
            )),
        },
    }
}

fn parse_engine_arg(v: &Value) -> anyhow::Result<Option<EngineKind>> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) if s.trim().is_empty() => Ok(None),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "chromium" => Ok(Some(EngineKind::Chromium)),
            "webkit" => Ok(Some(EngineKind::WebKit)),
            "ios-safari" | "ios" => Ok(Some(EngineKind::IosSafari)),
            other => anyhow::bail!(
                "invalid engine '{other}': expected 'chromium', 'webkit', or 'ios-safari'"
            ),
        },
        _ => anyhow::bail!("invalid 'engine': expected string 'chromium', 'webkit', or 'ios-safari'"),
    }
}

fn parse_viewport_arg(v: &Value) -> anyhow::Result<Option<ViewportConfig>> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let (w_str, h_str) = trimmed
                .split_once('x')
                .or_else(|| trimmed.split_once('X'))
                .ok_or_else(|| {
                    anyhow::anyhow!("invalid viewport '{trimmed}': expected 'WIDTHxHEIGHT' (e.g. '1280x800')")
                })?;
            let width: u32 = w_str
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid viewport width in '{trimmed}'"))?;
            let height: u32 = h_str
                .trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid viewport height in '{trimmed}'"))?;
            if width == 0 || height == 0 {
                anyhow::bail!("viewport width and height must be positive");
            }
            Ok(Some(ViewportConfig {
                width,
                height,
                device_scale_factor: 1.0,
            }))
        }
        Value::Object(map) => {
            let width = map
                .get("width")
                .and_then(Value::as_u64)
                .ok_or_else(|| anyhow::anyhow!("viewport object missing integer 'width'"))?;
            let height = map
                .get("height")
                .and_then(Value::as_u64)
                .ok_or_else(|| anyhow::anyhow!("viewport object missing integer 'height'"))?;
            if width == 0 || height == 0 || width > u32::MAX as u64 || height > u32::MAX as u64 {
                anyhow::bail!("viewport width and height must be positive 32-bit integers");
            }
            let device_scale_factor = map
                .get("device_scale_factor")
                .and_then(Value::as_f64)
                .unwrap_or(1.0);
            Ok(Some(ViewportConfig {
                width: width as u32,
                height: height as u32,
                device_scale_factor,
            }))
        }
        _ => anyhow::bail!("invalid 'viewport': expected 'WIDTHxHEIGHT' string or {{ width, height }} object"),
    }
}

fn require_str<'a>(args: &'a Value, key: &str) -> anyhow::Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("missing required string argument '{key}'"))
}

fn require_target(args: &Value) -> anyhow::Result<&str> {
    args.get("ref_or_selector")
        .or_else(|| args.get("target"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("missing required string argument 'ref_or_selector'"))
}

fn text_content(text: impl Into<String>) -> Vec<Value> {
    vec![json!({ "type": "text", "text": text.into() })]
}

fn update_tab_from_response(
    sessions: &mut SessionManager,
    session_name: &str,
    tab_id: &str,
    resp: &RpcResponse,
) {
    if let Some(ResponsePayload::Capsule(ref cap)) = resp.data {
        sessions.update_tab_metadata(
            session_name,
            tab_id,
            Some(&cap.url),
            Some(&cap.title),
        );
    } else if let Some(ref stamp) = resp.page_url {
        sessions.update_tab_metadata(session_name, tab_id, Some(&stamp.url), None);
    }
}

async fn ensure_root_materialized(
    paths: &RuntimePaths,
    sessions: &mut SessionManager,
    session_name: &str,
) -> anyhow::Result<String> {
    let (root_sid, engine, viewport, initialized) = sessions.root_init_info(session_name)?;
    if !initialized {
        let resp = send_command(
            paths,
            &root_sid,
            Command::Open(OpenOpts {
                url: "about:blank".to_string(),
                engine,
                as_profile: None,
                viewport,
                snap: false,
                strict_settle: false,
                timeout_ms: None,
                wait_until: Some("commit".to_string()),
            }),
            true,
        )
        .await?;
        if resp.status == ResponseStatus::Error {
            anyhow::bail!("{}", format_response_human(&resp, mcp_show_secrets()));
        }
        sessions.mark_initialized(session_name);
    }
    Ok(root_sid)
}

async fn handle_tool_call(
    paths: &RuntimePaths,
    sessions: &mut SessionManager,
    name: &str,
    args: &Value,
) -> anyhow::Result<Vec<Value>> {
    let show_secrets = mcp_show_secrets();

    match name {
        // --- Multi-session management ---
        "browser_session_create" => {
            let explicit_name = args.get("name").and_then(Value::as_str);
            let engine = parse_engine_arg(&args["engine"])?;
            let viewport = parse_viewport_arg(&args["viewport"])?;
            let headless = args.get("headless").and_then(Value::as_bool);

            let created = sessions.create_session(explicit_name, engine, viewport.clone(), headless)?;

            // Materialize the isolated BrowserContext in playrightd immediately.
            let init_resp = send_command(
                paths,
                &created.daemon_session_id,
                Command::Open(OpenOpts {
                    url: "about:blank".to_string(),
                    engine: created.engine,
                    as_profile: None,
                    viewport,
                    snap: false,
                    strict_settle: false,
                    timeout_ms: None,
                    wait_until: Some("commit".to_string()),
                }),
                true,
            )
            .await;

            match init_resp {
                Ok(resp) if resp.status == ResponseStatus::Ok => {
                    sessions.mark_initialized(&created.name);
                }
                Ok(resp) => {
                    let _ = sessions.remove_session(&created.name);
                    anyhow::bail!("{}", format_response_human(&resp, show_secrets));
                }
                Err(e) => {
                    let _ = sessions.remove_session(&created.name);
                    return Err(e);
                }
            }

            let out = serde_json::to_string_pretty(&json!({
                "session": created.name,
                "tab_id": created.tab_id,
                "engine": created.engine.unwrap_or(EngineKind::Chromium).to_string(),
                "headless": created.headless,
                "url": "about:blank"
            }))?;
            Ok(text_content(out))
        }

        "browser_session_list" => {
            let list = sessions.list_sessions(show_secrets);
            let out = serde_json::to_string_pretty(&json!({
                "sessions": list,
                "count": list.len(),
                "max_sessions": sessions.max_sessions
            }))?;
            Ok(text_content(out))
        }

        "browser_session_close" => {
            let session_name = require_str(args, "session")?;
            let daemon_ids = sessions.remove_session(session_name)?;
            let closed_tabs = daemon_ids.len();
            for daemon_sid in daemon_ids {
                let _ = send_command_no_retry(
                    paths,
                    &daemon_sid,
                    Command::CloseSession {
                        target_session: Some(daemon_sid.clone()),
                        all: false,
                    },
                    false,
                )
                .await;
            }
            let out = serde_json::to_string_pretty(&json!({
                "session": session_name,
                "closed": true,
                "closed_tabs": closed_tabs
            }))?;
            Ok(text_content(out))
        }

        // --- Multi-tab management ---
        "browser_tab_new" => {
            let session_name = sessions.ensure_session_name(args.get("session").and_then(Value::as_str))?;
            sessions.ensure_can_add_tab(&session_name)?;
            let root_sid = ensure_root_materialized(paths, sessions, &session_name).await?;

            let resp = send_command(paths, &root_sid, Command::ContextNewPage, true).await?;
            if resp.status == ResponseStatus::Error {
                anyhow::bail!("{}", format_response_human(&resp, show_secrets));
            }
            let child_sid = match resp.data {
                Some(ResponsePayload::LeaseCreated { session_id, .. }) => session_id,
                other => {
                    anyhow::bail!("unexpected daemon response for new tab: {other:?}")
                }
            };

            let mut tab_url = "about:blank".to_string();
            let mut tab_title = String::new();

            if let Some(raw_url) = args
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let url = validate_http_url(raw_url)?;
                let (_, engine, viewport, _) = sessions.root_init_info(&session_name)?;
                let nav_result = send_command(
                    paths,
                    &child_sid,
                    Command::Open(OpenOpts {
                        url: url.clone(),
                        engine,
                        as_profile: None,
                        viewport,
                        snap: false,
                        strict_settle: false,
                        timeout_ms: args.get("timeout_ms").and_then(Value::as_u64),
                        wait_until: args
                            .get("wait_until")
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                    }),
                    true,
                )
                .await;
                let nav_resp = match nav_result {
                    Ok(resp) if resp.status != ResponseStatus::Error => resp,
                    Ok(resp) => {
                        let _ = send_command_no_retry(
                            paths,
                            &child_sid,
                            Command::CloseSession {
                                target_session: Some(child_sid.clone()),
                                all: false,
                            },
                            false,
                        )
                        .await;
                        anyhow::bail!("{}", format_response_human(&resp, show_secrets));
                    }
                    Err(err) => {
                        let _ = send_command_no_retry(
                            paths,
                            &child_sid,
                            Command::CloseSession {
                                target_session: Some(child_sid.clone()),
                                all: false,
                            },
                            false,
                        )
                        .await;
                        return Err(err);
                    }
                };
                if let Some(ResponsePayload::Capsule(ref cap)) = nav_resp.data {
                    tab_url = cap.url.clone();
                    tab_title = cap.title.clone();
                } else if let Some(ref stamp) = nav_resp.page_url {
                    tab_url = stamp.url.clone();
                } else {
                    tab_url = url.to_string();
                }
            }

            let tab = sessions.add_tab(&session_name, child_sid, tab_url, tab_title)?;
            let out = serde_json::to_string_pretty(&json!({
                "session": session_name,
                "tab_id": tab.tab_id,
                "url": maybe_redact_url(&tab.url, show_secrets),
                "title": tab.title,
                "active": true
            }))?;
            Ok(text_content(out))
        }

        "browser_tab_list" => {
            let session_name = sessions.ensure_session_name(args.get("session").and_then(Value::as_str))?;
            let tabs = sessions.list_tabs(&session_name, show_secrets)?;
            let out = serde_json::to_string_pretty(&json!({
                "session": session_name,
                "tabs": tabs,
                "count": tabs.len()
            }))?;
            Ok(text_content(out))
        }

        "browser_tab_select" => {
            let session_name = sessions.ensure_session_name(args.get("session").and_then(Value::as_str))?;
            let tab_id = require_str(args, "tab_id")?;
            let tab = sessions.select_tab(&session_name, tab_id)?;
            // Best-effort bring to front in the daemon (ignore errors if page isn't materialized yet).
            let _ = send_command_no_retry(paths, &tab.daemon_session_id, Command::BringToFront, false).await;
            let out = serde_json::to_string_pretty(&json!({
                "session": session_name,
                "tab_id": tab.tab_id,
                "url": maybe_redact_url(&tab.url, show_secrets),
                "title": tab.title,
                "active": true
            }))?;
            Ok(text_content(out))
        }

        "browser_tab_close" => {
            let session_name = sessions.ensure_session_name(args.get("session").and_then(Value::as_str))?;
            let tab_id = require_str(args, "tab_id")?;
            let removed = sessions.remove_tab(&session_name, tab_id)?;
            let _ = send_command_no_retry(
                paths,
                &removed.daemon_session_id,
                Command::CloseSession {
                    target_session: Some(removed.daemon_session_id.clone()),
                    all: false,
                },
                false,
            )
            .await;
            let out = serde_json::to_string_pretty(&json!({
                "session": session_name,
                "tab_id": tab_id,
                "closed": true,
                "session_closed": removed.session_closed,
                "active_tab_id": removed.next_active_tab_id
            }))?;
            Ok(text_content(out))
        }

        // --- Core browser automation tools ---
        "browser_navigate" => {
            let url = validate_http_url(require_str(args, "url")?)?;
            let target = sessions.resolve_target(
                args.get("session").and_then(Value::as_str),
                args.get("tab_id").and_then(Value::as_str),
            )?;
            let resp = send_command(
                paths,
                &target.daemon_session_id,
                Command::Open(OpenOpts {
                    url,
                    engine: target.engine,
                    as_profile: None,
                    viewport: target.viewport,
                    snap: args.get("snap").and_then(Value::as_bool).unwrap_or(true),
                    strict_settle: args
                        .get("strict_settle")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    timeout_ms: args.get("timeout_ms").and_then(Value::as_u64),
                    wait_until: args
                        .get("wait_until")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                }),
                true,
            )
            .await?;
            let rendered = format_response_human(&resp, show_secrets);
            if resp.status == ResponseStatus::Error {
                anyhow::bail!("{rendered}");
            }
            update_tab_from_response(sessions, &target.session_name, &target.tab_id, &resp);
            Ok(text_content(format!(
                "[mcp session={} tab={}]\n{rendered}",
                target.session_name, target.tab_id
            )))
        }

        "browser_snapshot" => {
            let target = sessions.resolve_target(
                args.get("session").and_then(Value::as_str),
                args.get("tab_id").and_then(Value::as_str),
            )?;
            let resp = send_command(
                paths,
                &target.daemon_session_id,
                Command::Snap(SnapOpts {
                    full_page: args
                        .get("full_page")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    raw_only: false,
                    cached: args
                        .get("cached")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    out_path: None,
                }),
                true,
            )
            .await?;
            let rendered = format_response_human(&resp, show_secrets);
            if resp.status == ResponseStatus::Error {
                anyhow::bail!("{rendered}");
            }
            update_tab_from_response(sessions, &target.session_name, &target.tab_id, &resp);
            Ok(text_content(format!(
                "[mcp session={} tab={}]\n{rendered}",
                target.session_name, target.tab_id
            )))
        }

        "browser_click" => {
            let selector = require_target(args)?;
            let target = sessions.resolve_target(
                args.get("session").and_then(Value::as_str),
                args.get("tab_id").and_then(Value::as_str),
            )?;
            let resp = send_command(
                paths,
                &target.daemon_session_id,
                Command::Click(ClickOpts {
                    target: selector.to_string(),
                    button: MouseButton::Left,
                    click_count: 1,
                    force: args.get("force").and_then(Value::as_bool).unwrap_or(false),
                    snap: args.get("snap").and_then(Value::as_bool).unwrap_or(true),
                    strict_settle: false,
                    timeout_ms: args.get("timeout_ms").and_then(Value::as_u64),
                }),
                true,
            )
            .await?;
            let rendered = format_response_human(&resp, show_secrets);
            if resp.status == ResponseStatus::Error {
                anyhow::bail!("{rendered}");
            }
            update_tab_from_response(sessions, &target.session_name, &target.tab_id, &resp);
            Ok(text_content(rendered))
        }

        "browser_fill" => {
            let selector = require_target(args)?;
            let value = args
                .get("value")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("missing required string argument 'value'"))?;
            let target = sessions.resolve_target(
                args.get("session").and_then(Value::as_str),
                args.get("tab_id").and_then(Value::as_str),
            )?;
            let resp = send_command(
                paths,
                &target.daemon_session_id,
                Command::Fill(FillOpts {
                    target: selector.to_string(),
                    value: value.to_string(),
                    clear: args.get("clear").and_then(Value::as_bool).unwrap_or(true),
                    snap: args.get("snap").and_then(Value::as_bool).unwrap_or(false),
                    strict_settle: false,
                    timeout_ms: args.get("timeout_ms").and_then(Value::as_u64),
                }),
                true,
            )
            .await?;
            let rendered = format_response_human(&resp, show_secrets);
            if resp.status == ResponseStatus::Error {
                anyhow::bail!("{rendered}");
            }
            update_tab_from_response(sessions, &target.session_name, &target.tab_id, &resp);
            Ok(text_content(rendered))
        }

        "browser_type" => {
            let selector = require_target(args)?;
            let text = args
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("missing required string argument 'text'"))?;
            let target = sessions.resolve_target(
                args.get("session").and_then(Value::as_str),
                args.get("tab_id").and_then(Value::as_str),
            )?;
            let resp = send_command(
                paths,
                &target.daemon_session_id,
                Command::Type(TypeOpts {
                    target: selector.to_string(),
                    text: text.to_string(),
                    delay_ms: args.get("delay_ms").and_then(Value::as_u64).unwrap_or(0),
                    snap: args.get("snap").and_then(Value::as_bool).unwrap_or(false),
                    strict_settle: false,
                    timeout_ms: args.get("timeout_ms").and_then(Value::as_u64),
                }),
                true,
            )
            .await?;
            let rendered = format_response_human(&resp, show_secrets);
            if resp.status == ResponseStatus::Error {
                anyhow::bail!("{rendered}");
            }
            update_tab_from_response(sessions, &target.session_name, &target.tab_id, &resp);
            Ok(text_content(rendered))
        }

        "browser_press" => {
            let key = require_str(args, "key")?;
            let target = sessions.resolve_target(
                args.get("session").and_then(Value::as_str),
                args.get("tab_id").and_then(Value::as_str),
            )?;
            let focus_target = args
                .get("ref_or_selector")
                .or_else(|| args.get("target"))
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let resp = send_command(
                paths,
                &target.daemon_session_id,
                Command::Press(PressOpts {
                    key: key.to_string(),
                    target: focus_target,
                    snap: args.get("snap").and_then(Value::as_bool).unwrap_or(false),
                    strict_settle: false,
                    timeout_ms: args.get("timeout_ms").and_then(Value::as_u64),
                    settle_mode: None,
                }),
                true,
            )
            .await?;
            let rendered = format_response_human(&resp, show_secrets);
            if resp.status == ResponseStatus::Error {
                anyhow::bail!("{rendered}");
            }
            update_tab_from_response(sessions, &target.session_name, &target.tab_id, &resp);
            Ok(text_content(rendered))
        }

        "browser_evaluate" => {
            let expression = require_str(args, "expression")?;
            let target = sessions.resolve_target(
                args.get("session").and_then(Value::as_str),
                args.get("tab_id").and_then(Value::as_str),
            )?;
            let resp = send_command(
                paths,
                &target.daemon_session_id,
                Command::Eval(EvalOpts {
                    expression: expression.to_string(),
                    timeout_ms: args.get("timeout_ms").and_then(Value::as_u64),
                }),
                true,
            )
            .await?;
            let rendered = format_response_human(&resp, show_secrets);
            if resp.status == ResponseStatus::Error {
                anyhow::bail!("{rendered}");
            }
            update_tab_from_response(sessions, &target.session_name, &target.tab_id, &resp);
            Ok(text_content(rendered))
        }

        "browser_screenshot" => {
            let target = sessions.resolve_target(
                args.get("session").and_then(Value::as_str),
                args.get("tab_id").and_then(Value::as_str),
            )?;
            let resp = send_command(
                paths,
                &target.daemon_session_id,
                Command::Snap(SnapOpts {
                    full_page: args
                        .get("full_page")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    raw_only: true,
                    cached: false,
                    out_path: None,
                }),
                true,
            )
            .await?;
            if resp.status == ResponseStatus::Error {
                anyhow::bail!("{}", format_response_human(&resp, show_secrets));
            }
            update_tab_from_response(sessions, &target.session_name, &target.tab_id, &resp);
            let Some(ResponsePayload::Capsule(cap)) = resp.data else {
                anyhow::bail!("daemon returned no screenshot capsule");
            };
            let frame_path = cap
                .frame_path
                .as_deref()
                .or(cap.raw_frame_path.as_deref())
                .ok_or_else(|| anyhow::anyhow!("daemon did not produce a screenshot frame"))?;
            let bytes = tokio::fs::read(frame_path).await.map_err(|e| {
                anyhow::anyhow!("failed to read captured screenshot '{frame_path}': {e}")
            })?;
            let mime = detect_image_mime(&bytes);
            let encoded = encode_base64(&bytes);
            let summary = format!(
                "Captured screenshot ({}x{}, {}, session={}, tab={}, url={})",
                cap.frame_width.unwrap_or(0),
                cap.frame_height.unwrap_or(0),
                mime,
                target.session_name,
                target.tab_id,
                maybe_redact_url(&cap.url, show_secrets)
            );
            Ok(vec![
                json!({
                    "type": "image",
                    "data": encoded,
                    "mimeType": mime
                }),
                json!({
                    "type": "text",
                    "text": summary
                }),
            ])
        }

        "browser_console" => {
            let target = sessions.resolve_target(
                args.get("session").and_then(Value::as_str),
                args.get("tab_id").and_then(Value::as_str),
            )?;
            let resp = send_command(
                paths,
                &target.daemon_session_id,
                Command::GetConsole {
                    errors_only: args
                        .get("errors_only")
                        .or_else(|| args.get("errors"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    clear: args.get("clear").and_then(Value::as_bool).unwrap_or(false),
                    limit: args.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize,
                },
                true,
            )
            .await?;
            let rendered = format_response_human(&resp, show_secrets);
            if resp.status == ResponseStatus::Error {
                anyhow::bail!("{rendered}");
            }
            Ok(text_content(rendered))
        }

        "browser_network" => {
            let target = sessions.resolve_target(
                args.get("session").and_then(Value::as_str),
                args.get("tab_id").and_then(Value::as_str),
            )?;
            let resp = send_command(
                paths,
                &target.daemon_session_id,
                Command::GetNetwork {
                    errors_only: args
                        .get("errors_only")
                        .or_else(|| args.get("errors"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    clear: args.get("clear").and_then(Value::as_bool).unwrap_or(false),
                    limit: args.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize,
                    since_seq: 0,
                    include_started: args
                        .get("include_started")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                },
                true,
            )
            .await?;
            let rendered = format_response_human(&resp, show_secrets);
            if resp.status == ResponseStatus::Error {
                anyhow::bail!("{rendered}");
            }
            Ok(text_content(rendered))
        }

        // --- MCP v2 agent-native tools ---
        "browser_batch" => {
            let target = sessions.resolve_target(
                args.get("session").and_then(Value::as_str),
                args.get("tab_id").and_then(Value::as_str),
            )?;
            let (steps, want_snap) =
                parse_mcp_batch_steps(args, target.engine, target.viewport.clone())?;
            let snap = args
                .get("snap")
                .and_then(Value::as_bool)
                .unwrap_or(true)
                || want_snap;
            let resp = send_command(
                paths,
                &target.daemon_session_id,
                Command::BatchDo {
                    steps,
                    snap,
                    strict_settle: false,
                    timeout_ms: args.get("timeout_ms").and_then(Value::as_u64),
                },
                true,
            )
            .await?;
            let rendered = format_response_human(&resp, show_secrets);
            if resp.status == ResponseStatus::Error {
                anyhow::bail!("{rendered}");
            }
            update_tab_from_response(sessions, &target.session_name, &target.tab_id, &resp);
            Ok(text_content(format!(
                "[mcp session={} tab={}]\n{rendered}",
                target.session_name, target.tab_id
            )))
        }

        "browser_audit" => {
            let raw_gates = args
                .get("gates")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("all");
            let gates = parse_explore_audit_gates(raw_gates)?;
            let target = sessions.resolve_target(
                args.get("session").and_then(Value::as_str),
                args.get("tab_id").and_then(Value::as_str),
            )?;
            let resp = send_command(
                paths,
                &target.daemon_session_id,
                Command::Eval(EvalOpts {
                    expression: MCP_AUDIT_PROBE_EXPRESSION.to_string(),
                    timeout_ms: args.get("timeout_ms").and_then(Value::as_u64).or(Some(10_000)),
                }),
                true,
            )
            .await?;
            if resp.status == ResponseStatus::Error {
                anyhow::bail!("{}", format_response_human(&resp, show_secrets));
            }
            let Some(ResponsePayload::EvalResult(val)) = resp.data else {
                anyhow::bail!("audit probe returned no result");
            };
            let raw_url = val.get("url").and_then(Value::as_str).unwrap_or("");
            let safe_url = redact_ai_prompt_secrets(raw_url);
            let mut result_obj = serde_json::Map::new();
            result_obj.insert("session".to_string(), json!(target.session_name));
            result_obj.insert("tab_id".to_string(), json!(target.tab_id));
            result_obj.insert("url".to_string(), json!(safe_url));
            result_obj.insert("gates".to_string(), json!(raw_gates));
            if gates.a11y {
                result_obj.insert(
                    "a11y".to_string(),
                    redact_mcp_json_value(val.get("a11y").cloned().unwrap_or(json!({}))),
                );
            }
            if gates.perf {
                result_obj.insert(
                    "perf".to_string(),
                    redact_mcp_json_value(val.get("perf").cloned().unwrap_or(json!({}))),
                );
            }
            if gates.security {
                let mut sec = redact_mcp_json_value(val.get("security").cloned().unwrap_or(json!({})));
                if let Some(obj) = sec.as_object_mut() {
                    obj.insert("secretInUrl".to_string(), json!(safe_url.contains("<redacted>")));
                }
                result_obj.insert("security".to_string(), sec);
            }
            result_obj.insert("redacted".to_string(), json!(true));
            Ok(text_content(serde_json::to_string_pretty(&Value::Object(
                result_obj,
            ))?))
        }

        "browser_export_test" => {
            let target = sessions.resolve_target(
                args.get("session").and_then(Value::as_str),
                args.get("tab_id").and_then(Value::as_str),
            )?;
            let test_name = args
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let include_assertions = args
                .get("include_assertions")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let resp = send_command(
                paths,
                &target.daemon_session_id,
                Command::ExportTest {
                    output_path: None,
                    test_name,
                    include_assertions,
                },
                true,
            )
            .await?;
            if resp.status == ResponseStatus::Error {
                anyhow::bail!("{}", format_response_human(&resp, show_secrets));
            }
            let (code, step_count) = match resp.data {
                Some(ResponsePayload::ExportedTest {
                    code, step_count, ..
                }) => (redact_ai_prompt_secrets(&code), step_count),
                _ => anyhow::bail!("daemon returned no exported test payload"),
            };
            let out = serde_json::to_string_pretty(&json!({
                "session": target.session_name,
                "tab_id": target.tab_id,
                "spec": code,
                "step_count": step_count,
                "redacted": true
            }))?;
            Ok(text_content(out))
        }

        "browser_ai_prompt" => {
            let target = sessions.resolve_target(
                args.get("session").and_then(Value::as_str),
                args.get("tab_id").and_then(Value::as_str),
            )?;
            let snap_resp = send_command(
                paths,
                &target.daemon_session_id,
                Command::Snap(SnapOpts {
                    full_page: false,
                    raw_only: false,
                    cached: true,
                    out_path: None,
                }),
                true,
            )
            .await?;
            let console_resp = send_command(
                paths,
                &target.daemon_session_id,
                Command::GetConsole {
                    errors_only: true,
                    clear: false,
                    limit: 25,
                },
                true,
            )
            .await
            .ok();
            let network_resp = send_command(
                paths,
                &target.daemon_session_id,
                Command::GetNetwork {
                    errors_only: true,
                    clear: false,
                    limit: 25,
                    since_seq: 0,
                    include_started: false,
                },
                true,
            )
            .await
            .ok();

            let mut md = String::new();
            md.push_str("## PlayRight Session Diagnostic\n\n");
            md.push_str(&format!(
                "- **Session:** `{}` (tab `{}`)\n",
                target.session_name, target.tab_id
            ));
            if let Some(ResponsePayload::Capsule(cap)) = snap_resp.data {
                md.push_str(&format!("- **URL:** `{}`\n", cap.url));
                if !cap.title.is_empty() {
                    md.push_str(&format!("- **Title:** {}\n", cap.title));
                }
                if !cap.refs.is_empty() {
                    md.push_str("\n### Interactive Refs\n");
                    for r in cap.refs.iter().take(20) {
                        md.push_str(&format!("- `@{}` {} \"{}\"\n", r.ref_id, r.role, r.name));
                    }
                }
            }
            if let Some(events) = console_resp.and_then(|resp| match resp.data {
                Some(ResponsePayload::TelemetryList(events)) if !events.is_empty() => Some(events),
                _ => None,
            }) {
                md.push_str("\n### Console Errors\n");
                for ev in events.iter().take(15) {
                    let msg = match &ev.kind {
                        TelemetryEventKind::ConsoleError { message, .. }
                        | TelemetryEventKind::UncaughtError { message, .. }
                        | TelemetryEventKind::ConsoleWarn { message, .. }
                        | TelemetryEventKind::ConsoleInfo { message, .. } => message,
                        _ => continue,
                    };
                    md.push_str(&format!("- {msg}\n"));
                }
            }
            if let Some(events) = network_resp.and_then(|resp| match resp.data {
                Some(ResponsePayload::TelemetryList(events)) if !events.is_empty() => Some(events),
                _ => None,
            }) {
                md.push_str("\n### Failed Network Requests\n");
                for ev in events.iter().take(15) {
                    match &ev.kind {
                        TelemetryEventKind::HttpFailure {
                            method,
                            url,
                            status,
                            ..
                        }
                        | TelemetryEventKind::HttpRequest {
                            method,
                            url,
                            status,
                            ..
                        } => {
                            md.push_str(&format!("- HTTP {status} {method} `{url}`\n"));
                        }
                        TelemetryEventKind::RequestFailed {
                            method,
                            url,
                            error_text,
                            ..
                        } => {
                            md.push_str(&format!("- FAILED {method} `{url}` ({error_text})\n"));
                        }
                        _ => {}
                    }
                }
            }
            let redacted = redact_ai_prompt_secrets(&md);
            Ok(text_content(redacted))
        }

        "browser_session_pin" => {
            let pinned = args
                .get("pinned")
                .and_then(Value::as_bool)
                .ok_or_else(|| anyhow::anyhow!("missing required boolean argument 'pinned'"))?;
            let target = sessions.resolve_target(
                args.get("session").and_then(Value::as_str),
                args.get("tab_id").and_then(Value::as_str),
            )?;
            let resp = send_command(
                paths,
                &target.daemon_session_id,
                Command::SetPinned { pinned },
                true,
            )
            .await?;
            if resp.status == ResponseStatus::Error {
                anyhow::bail!("{}", format_response_human(&resp, show_secrets));
            }
            let out = serde_json::to_string_pretty(&json!({
                "session": target.session_name,
                "tab_id": target.tab_id,
                "pinned": pinned
            }))?;
            Ok(text_content(out))
        }

        "browser_wait_for" => {
            let wait_opts = parse_mcp_wait_opts(args)?;
            let target = sessions.resolve_target(
                args.get("session").and_then(Value::as_str),
                args.get("tab_id").and_then(Value::as_str),
            )?;
            let resp = send_command(
                paths,
                &target.daemon_session_id,
                Command::Wait(wait_opts),
                true,
            )
            .await?;
            let rendered = format_response_human(&resp, show_secrets);
            if resp.status == ResponseStatus::Error {
                anyhow::bail!("{rendered}");
            }
            update_tab_from_response(sessions, &target.session_name, &target.tab_id, &resp);
            Ok(text_content(rendered))
        }

        other => anyhow::bail!("unknown tool '{other}'"),
    }
}

fn redact_mcp_json_value(v: Value) -> Value {
    match v {
        Value::String(s) => Value::String(redact_ai_prompt_secrets(&s)),
        Value::Array(arr) => Value::Array(arr.into_iter().map(redact_mcp_json_value).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, val)| (k, redact_mcp_json_value(val)))
                .collect(),
        ),
        other => other,
    }
}

fn parse_mcp_wait_opts(args: &Value) -> anyhow::Result<WaitOpts> {
    let text = args
        .get("text")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let selector = args
        .get("selector")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let url = args
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let ms = args.get("ms").and_then(Value::as_u64);
    if ms.is_some_and(|m| m == 0 || m > MAX_MCP_WAIT_TIMEOUT_MS) {
        anyhow::bail!("'ms' must be between 1 and {MAX_MCP_WAIT_TIMEOUT_MS}");
    }
    if text.is_none() && selector.is_none() && url.is_none() && ms.is_none() {
        anyhow::bail!(
            "browser_wait_for requires at least one of 'text', 'selector', 'url', or 'ms'"
        );
    }
    let timeout_ms = match args.get("timeout_ms").and_then(Value::as_u64) {
        Some(t) if t == 0 || t > MAX_MCP_WAIT_TIMEOUT_MS => {
            anyhow::bail!("'timeout_ms' must be between 1 and {MAX_MCP_WAIT_TIMEOUT_MS}");
        }
        Some(t) => Some(t),
        None => Some(10_000),
    };
    Ok(WaitOpts {
        text,
        url,
        selector,
        ms,
        timeout_ms,
    })
}

fn parse_mcp_batch_steps(
    args: &Value,
    engine: Option<EngineKind>,
    viewport: Option<ViewportConfig>,
) -> anyhow::Result<(Vec<BatchStep>, bool)> {
    let raw_steps = args
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("missing required array argument 'steps'"))?;
    if raw_steps.is_empty() {
        anyhow::bail!("'steps' must contain at least 1 step");
    }
    if raw_steps.len() > MAX_MCP_BATCH_STEPS {
        anyhow::bail!(
            "'steps' exceeds maximum of {MAX_MCP_BATCH_STEPS} steps (got {})",
            raw_steps.len()
        );
    }

    let mut steps = Vec::with_capacity(raw_steps.len());
    let mut want_snap = false;
    for (idx, item) in raw_steps.iter().enumerate() {
        match item {
            Value::String(s) => {
                let parsed = parse_batch_step(s)
                    .map_err(|e| anyhow::anyhow!("invalid step[{idx}] '{s}': {e}"))?;
                if let BatchStep::Open(ref o) = parsed {
                    validate_http_url(&o.url)
                        .map_err(|e| anyhow::anyhow!("invalid URL in step[{idx}]: {e}"))?;
                }
                steps.push(parsed);
            }
            Value::Object(map) => {
                let action = map
                    .get("action")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("step[{idx}] missing string 'action'"))?;
                match action.to_ascii_lowercase().as_str() {
                    "open" | "navigate" => {
                        let url = validate_http_url(require_str(item, "url")?)
                            .map_err(|e| anyhow::anyhow!("invalid URL in step[{idx}]: {e}"))?;
                        steps.push(BatchStep::Open(OpenOpts {
                            url,
                            engine,
                            as_profile: None,
                            viewport: viewport.clone(),
                            snap: false,
                            strict_settle: false,
                            timeout_ms: map.get("timeout_ms").and_then(Value::as_u64),
                            wait_until: None,
                        }));
                    }
                    "click" => {
                        let target = require_target(item)?.to_string();
                        steps.push(BatchStep::Click(ClickOpts {
                            target,
                            button: MouseButton::Left,
                            click_count: 1,
                            force: map.get("force").and_then(Value::as_bool).unwrap_or(false),
                            snap: false,
                            strict_settle: false,
                            timeout_ms: map.get("timeout_ms").and_then(Value::as_u64),
                        }));
                    }
                    "fill" => {
                        let target = require_target(item)?.to_string();
                        let value = map
                            .get("value")
                            .and_then(Value::as_str)
                            .ok_or_else(|| anyhow::anyhow!("step[{idx}] fill missing 'value'"))?
                            .to_string();
                        steps.push(BatchStep::Fill(FillOpts {
                            target,
                            value,
                            clear: map.get("clear").and_then(Value::as_bool).unwrap_or(true),
                            snap: false,
                            strict_settle: false,
                            timeout_ms: map.get("timeout_ms").and_then(Value::as_u64),
                        }));
                    }
                    "type" => {
                        let target = require_target(item)?.to_string();
                        let text = map
                            .get("text")
                            .and_then(Value::as_str)
                            .ok_or_else(|| anyhow::anyhow!("step[{idx}] type missing 'text'"))?
                            .to_string();
                        steps.push(BatchStep::Type(TypeOpts {
                            target,
                            text,
                            delay_ms: map.get("delay_ms").and_then(Value::as_u64).unwrap_or(0),
                            snap: false,
                            strict_settle: false,
                            timeout_ms: map.get("timeout_ms").and_then(Value::as_u64),
                        }));
                    }
                    "press" => {
                        let key = require_str(item, "key")?.to_string();
                        let target = map
                            .get("ref_or_selector")
                            .or_else(|| map.get("target"))
                            .and_then(Value::as_str)
                            .map(ToString::to_string);
                        steps.push(BatchStep::Press(PressOpts {
                            key,
                            target,
                            snap: false,
                            strict_settle: false,
                            timeout_ms: map.get("timeout_ms").and_then(Value::as_u64),
                            settle_mode: None,
                        }));
                    }
                    "wait" => {
                        steps.push(BatchStep::Wait(parse_mcp_wait_opts(item)?));
                    }
                    "snap" | "snapshot" => {
                        want_snap = true;
                    }
                    other => {
                        anyhow::bail!(
                            "unsupported batch action '{other}' at step[{idx}]; valid: open, click, fill, type, press, wait, snap"
                        );
                    }
                }
            }
            _ => anyhow::bail!("step[{idx}] must be a string or object"),
        }
    }
    Ok((steps, want_snap))
}

fn detect_image_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else {
        "image/webp"
    }
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut chunks = input.chunks_exact(3);
    for chunk in &mut chunks {
        let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(n & 0x3f) as usize] as char);
    }
    match chunks.remainder() {
        [a] => {
            let n = (*a as u32) << 16;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push('=');
            out.push('=');
        }
        [a, b] => {
            let n = ((*a as u32) << 16) | ((*b as u32) << 8);
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "browser_session_create",
            "description": "Create a new isolated browser session (dedicated BrowserContext with its own cookies and storage) backed by the shared playrightd daemon.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Optional session name (random opaque ID generated if omitted)" },
                    "engine": { "type": "string", "enum": ["chromium", "webkit"], "description": "Browser engine override" },
                    "viewport": {
                        "description": "Viewport size as 'WIDTHxHEIGHT' (e.g. '1280x800') or { width, height, device_scale_factor? }",
                        "oneOf": [
                            { "type": "string" },
                            {
                                "type": "object",
                                "properties": {
                                    "width": { "type": "integer", "minimum": 1 },
                                    "height": { "type": "integer", "minimum": 1 },
                                    "device_scale_factor": { "type": "number" }
                                },
                                "required": ["width", "height"]
                            }
                        ]
                    },
                    "headless": { "type": "boolean", "description": "Whether the session runs headless (default: true unless server started with --headed)" }
                }
            }
        },
        {
            "name": "browser_session_list",
            "description": "List all active isolated browser sessions owned by this MCP server, including tab counts and current URLs.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "browser_session_close",
            "description": "Close an isolated browser session and all of its open tabs cleanly.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": "Session name to close" }
                },
                "required": ["session"]
            }
        },
        {
            "name": "browser_tab_new",
            "description": "Open a new tab (child page) inside an existing session, sharing cookies and storage with sibling tabs, and make it the active tab.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": "Target session name (defaults to 'default')" },
                    "url": { "type": "string", "description": "Optional URL to navigate the new tab to" },
                    "wait_until": { "type": "string", "enum": ["load", "domcontentloaded", "commit"] },
                    "timeout_ms": { "type": "integer" }
                }
            }
        },
        {
            "name": "browser_tab_list",
            "description": "List all open tabs in a session with tab_id, URL, title, and active indicator.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": "Target session name (defaults to 'default')" }
                }
            }
        },
        {
            "name": "browser_tab_select",
            "description": "Switch the active tab for subsequent browser tool calls on a session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": "Target session name (defaults to 'default')" },
                    "tab_id": { "type": "string", "description": "Tab ID returned by browser_tab_new or browser_tab_list" }
                },
                "required": ["tab_id"]
            }
        },
        {
            "name": "browser_tab_close",
            "description": "Close a specific tab in a session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": "Target session name (defaults to 'default')" },
                    "tab_id": { "type": "string", "description": "Tab ID to close" }
                },
                "required": ["tab_id"]
            }
        },
        {
            "name": "browser_navigate",
            "description": "Navigate a session/tab to a URL and return a compact PlayRight Context Capsule with interactive @N refs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": "Optional session name (auto-creates 'default' if omitted)" },
                    "tab_id": { "type": "string", "description": "Optional tab ID (uses session's active tab if omitted)" },
                    "url": { "type": "string", "description": "Destination URL" },
                    "snap": { "type": "boolean", "description": "Include interactive snapshot capsule (default: true)" },
                    "strict_settle": { "type": "boolean" },
                    "wait_until": { "type": "string", "enum": ["load", "domcontentloaded", "commit"] },
                    "timeout_ms": { "type": "integer" }
                },
                "required": ["url"]
            }
        },
        {
            "name": "browser_snapshot",
            "description": "Capture a compact PlayRight accessibility snapshot with interactive @N refs and telemetry delta.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": "Optional session name (defaults to 'default')" },
                    "tab_id": { "type": "string", "description": "Optional tab ID (defaults to active tab)" },
                    "full_page": { "type": "boolean" },
                    "cached": { "type": "boolean" }
                }
            }
        },
        {
            "name": "browser_click",
            "description": "Click an interactive element by @N ref, text=..., role=..., or CSS selector.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string" },
                    "tab_id": { "type": "string" },
                    "ref_or_selector": { "type": "string", "description": "@N ref from browser_snapshot, text=..., role=..., or CSS selector" },
                    "force": { "type": "boolean" },
                    "snap": { "type": "boolean" },
                    "timeout_ms": { "type": "integer" }
                },
                "required": ["ref_or_selector"]
            }
        },
        {
            "name": "browser_fill",
            "description": "Fill an input or textarea cleanly (React/Vue controlled-input safe).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string" },
                    "tab_id": { "type": "string" },
                    "ref_or_selector": { "type": "string" },
                    "value": { "type": "string" },
                    "clear": { "type": "boolean" },
                    "snap": { "type": "boolean" },
                    "timeout_ms": { "type": "integer" }
                },
                "required": ["ref_or_selector", "value"]
            }
        },
        {
            "name": "browser_type",
            "description": "Type text character-by-character into an element with optional keystroke delay.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string" },
                    "tab_id": { "type": "string" },
                    "ref_or_selector": { "type": "string" },
                    "text": { "type": "string" },
                    "delay_ms": { "type": "integer" },
                    "snap": { "type": "boolean" },
                    "timeout_ms": { "type": "integer" }
                },
                "required": ["ref_or_selector", "text"]
            }
        },
        {
            "name": "browser_press",
            "description": "Press a keyboard key or shortcut (e.g. 'Enter', 'Escape', 'Meta+k').",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string" },
                    "tab_id": { "type": "string" },
                    "key": { "type": "string" },
                    "ref_or_selector": { "type": "string", "description": "Optional element to focus before pressing key" },
                    "snap": { "type": "boolean" },
                    "timeout_ms": { "type": "integer" }
                },
                "required": ["key"]
            }
        },
        {
            "name": "browser_evaluate",
            "description": "Evaluate a JavaScript expression in the target page and return JSON.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string" },
                    "tab_id": { "type": "string" },
                    "expression": { "type": "string" },
                    "timeout_ms": { "type": "integer" }
                },
                "required": ["expression"]
            }
        },
        {
            "name": "browser_screenshot",
            "description": "Capture a screenshot of the current page and return it as MCP image content (base64 WebP/PNG).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string" },
                    "tab_id": { "type": "string" },
                    "full_page": { "type": "boolean", "description": "Capture the full scrollable page instead of the viewport" }
                }
            }
        },
        {
            "name": "browser_console",
            "description": "Inspect recent browser console messages and uncaught page errors for a session/tab.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string" },
                    "tab_id": { "type": "string" },
                    "errors_only": { "type": "boolean" },
                    "clear": { "type": "boolean" },
                    "limit": { "type": "integer" }
                }
            }
        },
        {
            "name": "browser_network",
            "description": "Inspect recent HTTP network requests and failures for a session/tab.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string" },
                    "tab_id": { "type": "string" },
                    "errors_only": { "type": "boolean" },
                    "clear": { "type": "boolean" },
                    "limit": { "type": "integer" },
                    "include_started": { "type": "boolean" }
                }
            }
        },
        {
            "name": "browser_batch",
            "description": "Execute up to 32 browser actions (open, click, fill, type, press, wait, snap) in a single daemon round-trip.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string" },
                    "tab_id": { "type": "string" },
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 32,
                        "description": "Ordered list of batch steps (CLI step strings or { action, ... } objects)"
                    },
                    "snap": { "type": "boolean", "description": "Capture interactive snapshot after the final step (default: true)" },
                    "timeout_ms": { "type": "integer" }
                },
                "required": ["steps"]
            }
        },
        {
            "name": "browser_audit",
            "description": "Run PlayRight's passive a11y, perf, and security quality audit probe on the active page and return redacted findings.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string" },
                    "tab_id": { "type": "string" },
                    "gates": { "type": "string", "description": "Comma-separated gates: a11y, perf, security, or all (default: all)" },
                    "timeout_ms": { "type": "integer" }
                }
            }
        },
        {
            "name": "browser_export_test",
            "description": "Export recorded session actions into a secret-redacted @crewkit/playright TypeScript spec.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string" },
                    "tab_id": { "type": "string" },
                    "name": { "type": "string", "description": "Optional test title" },
                    "include_assertions": { "type": "boolean", "description": "Include generated assertions (default: true)" }
                }
            }
        },
        {
            "name": "browser_ai_prompt",
            "description": "Generate a concise, secret-redacted Markdown diagnostic bundle (URL, title, refs, console errors, failed network requests) for debugging.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string" },
                    "tab_id": { "type": "string" }
                }
            }
        },
        {
            "name": "browser_session_pin",
            "description": "Pin or unpin an active browser session to protect it from idle eviction.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string" },
                    "tab_id": { "type": "string" },
                    "pinned": { "type": "boolean" }
                },
                "required": ["pinned"]
            }
        },
        {
            "name": "browser_wait_for",
            "description": "Wait for visible text, CSS selector, URL glob, or bounded duration (1..=30000ms) on the active page.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string" },
                    "tab_id": { "type": "string" },
                    "text": { "type": "string" },
                    "selector": { "type": "string" },
                    "url": { "type": "string" },
                    "ms": { "type": "integer", "minimum": 1, "maximum": 30000 },
                    "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 30000 }
                }
            }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn jsonrpc_initialize_handshake_negotiates_versions() {
        let req_2025 = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-03-26" }
        });
        match classify_jsonrpc_request(&req_2025) {
            ControlDispatch::Respond(resp) => {
                assert_eq!(resp["id"], 1);
                assert_eq!(resp["result"]["protocolVersion"], "2025-03-26");
                assert_eq!(resp["result"]["serverInfo"]["name"], "playright");
                assert!(resp["result"]["capabilities"]["tools"].is_object());
            }
            _ => panic!("expected initialize response"),
        }

        let req_2024 = json!({
            "jsonrpc": "2.0",
            "id": "init-2",
            "method": "initialize",
            "params": { "protocolVersion": "2024-11-05" }
        });
        match classify_jsonrpc_request(&req_2024) {
            ControlDispatch::Respond(resp) => {
                assert_eq!(resp["id"], "init-2");
                assert_eq!(resp["result"]["protocolVersion"], "2024-11-05");
            }
            _ => panic!("expected initialize response"),
        }

        // Notifications must produce no response.
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        assert!(matches!(classify_jsonrpc_request(&notif), ControlDispatch::Ignore));

        // Ping must succeed.
        let ping = json!({ "jsonrpc": "2.0", "id": 9, "method": "ping" });
        match classify_jsonrpc_request(&ping) {
            ControlDispatch::Respond(resp) => {
                assert_eq!(resp["id"], 9);
                assert_eq!(resp["result"], json!({}));
            }
            _ => panic!("expected ping response"),
        }
    }

    #[test]
    fn tools_list_schema_exposes_all_expected_tools() {
        let req = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
        let resp = match classify_jsonrpc_request(&req) {
            ControlDispatch::Respond(r) => r,
            _ => panic!("expected tools/list response"),
        };
        let tools = resp["result"]["tools"]
            .as_array()
            .expect("tools must be an array");
        let names: Vec<&str> = tools
            .iter()
            .map(|t| t["name"].as_str().expect("tool name"))
            .collect();

        let expected = [
            "browser_session_create",
            "browser_session_list",
            "browser_session_close",
            "browser_tab_new",
            "browser_tab_list",
            "browser_tab_select",
            "browser_tab_close",
            "browser_navigate",
            "browser_snapshot",
            "browser_click",
            "browser_fill",
            "browser_type",
            "browser_press",
            "browser_evaluate",
            "browser_screenshot",
            "browser_console",
            "browser_network",
            "browser_batch",
            "browser_audit",
            "browser_export_test",
            "browser_ai_prompt",
            "browser_session_pin",
            "browser_wait_for",
        ];
        for name in expected {
            assert!(
                names.contains(&name),
                "missing expected MCP tool '{name}' in {names:?}"
            );
        }
        assert_eq!(tools.len(), expected.len());

        for tool in tools {
            assert!(
                tool["description"].as_str().is_some_and(|s| !s.is_empty()),
                "tool {} missing description",
                tool["name"]
            );
            assert_eq!(
                tool["inputSchema"]["type"], "object",
                "tool {} inputSchema must be object",
                tool["name"]
            );
        }
    }

    #[test]
    fn invalid_jsonrpc_and_tool_call_params_return_errors() {
        // Non-object message
        match classify_jsonrpc_request(&json!(42)) {
            ControlDispatch::Respond(resp) => assert_eq!(resp["error"]["code"], -32600),
            _ => panic!("expected invalid request error"),
        }

        // Unknown method
        match classify_jsonrpc_request(&json!({ "jsonrpc": "2.0", "id": 3, "method": "nope/method" })) {
            ControlDispatch::Respond(resp) => {
                assert_eq!(resp["id"], 3);
                assert_eq!(resp["error"]["code"], -32601);
            }
            _ => panic!("expected method not found"),
        }

        // tools/call missing name
        match classify_jsonrpc_request(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "arguments": {} }
        })) {
            ControlDispatch::Respond(resp) => {
                assert_eq!(resp["id"], 4);
                assert_eq!(resp["error"]["code"], -32602);
            }
            _ => panic!("expected invalid params error"),
        }

        // tools/call with non-object arguments
        match classify_jsonrpc_request(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "browser_session_list", "arguments": "bad" }
        })) {
            ControlDispatch::Respond(resp) => {
                assert_eq!(resp["id"], 5);
                assert_eq!(resp["error"]["code"], -32602);
            }
            _ => panic!("expected invalid params error"),
        }
        // Invalid JSON-RPC id types (object / array) must be rejected with -32600
        match classify_jsonrpc_request(&json!({
            "jsonrpc": "2.0",
            "id": { "bad": true },
            "method": "ping"
        })) {
            ControlDispatch::Respond(resp) => {
                assert_eq!(resp["id"], Value::Null);
                assert_eq!(resp["error"]["code"], -32600);
            }
            _ => panic!("expected invalid request error for object id"),
        }

        match classify_jsonrpc_request(&json!({
            "jsonrpc": "2.0",
            "id": [1, 2],
            "method": "ping"
        })) {
            ControlDispatch::Respond(resp) => {
                assert_eq!(resp["id"], Value::Null);
                assert_eq!(resp["error"]["code"], -32600);
            }
            _ => panic!("expected invalid request error for array id"),
        }
    }

    #[test]
    fn session_manager_multi_session_and_multi_tab_lifecycle() {
        let mut mgr = SessionManager::with_limits(
            McpServerConfig {
                default_engine: Some(EngineKind::Chromium),
                headed: false,
            },
            3,
            2,
        );

        // Implicit default session creation via resolve_target
        let def = mgr.resolve_target(None, None).unwrap();
        assert_eq!(def.session_name, "default");
        assert_eq!(def.tab_id, "tab-1");

        // Conflicting headless mode rejected
        let conflict = mgr.create_session(Some("headed-conflict"), None, None, Some(false));
        assert!(conflict.is_err());

        // Explicit named session
        let s1 = mgr
            .create_session(Some("checkout"), Some(EngineKind::WebKit), None, Some(true))
            .unwrap();
        assert_eq!(s1.name, "checkout");
        assert_eq!(s1.tab_id, "tab-1");
        assert_eq!(s1.engine, Some(EngineKind::WebKit));
        assert!(s1.headless);

        // Duplicate name rejected
        assert!(mgr.create_session(Some("checkout"), None, None, None).is_err());

        // Unnamed opaque session
        let s2 = mgr.create_session(None, None, None, None).unwrap();
        assert!(s2.name.starts_with("sess-"));

        // Max concurrent session cap (3) enforced
        assert!(mgr.create_session(Some("overflow"), None, None, None).is_err());

        // Multi-tab operations within 'checkout'
        let tab2 = mgr
            .add_tab(
                "checkout",
                "daemon-child-2".to_string(),
                "https://example.test/cart".to_string(),
                "Cart".to_string(),
            )
            .unwrap();
        assert_eq!(tab2.tab_id, "tab-2");

        // Per-session tab cap (2) enforced
        assert!(mgr.ensure_can_add_tab("checkout").is_err());
        assert!(mgr
            .add_tab(
                "checkout",
                "daemon-child-3".to_string(),
                "about:blank".to_string(),
                String::new(),
            )
            .is_err());

        // Newly added tab is active
        let resolved_active = mgr.resolve_target(Some("checkout"), None).unwrap();
        assert_eq!(resolved_active.tab_id, "tab-2");
        assert_eq!(resolved_active.daemon_session_id, "daemon-child-2");

        // Explicit tab_id overrides active tab without changing selection
        let resolved_tab1 = mgr.resolve_target(Some("checkout"), Some("tab-1")).unwrap();
        assert_eq!(resolved_tab1.tab_id, "tab-1");
        assert_eq!(resolved_tab1.daemon_session_id, s1.daemon_session_id);

        // Tab list reflects active indicator
        let tabs = mgr.list_tabs("checkout", false).unwrap();
        assert_eq!(tabs.len(), 2);
        assert!(!tabs[0].active);
        assert!(tabs[1].active);

        // Select tab-1
        mgr.select_tab("checkout", "tab-1").unwrap();
        assert_eq!(
            mgr.resolve_target(Some("checkout"), None).unwrap().tab_id,
            "tab-1"
        );

        // Closing root tab-1 while sibling tab-2 is open must be rejected so shared context is not destroyed
        let root_err = mgr.remove_tab("checkout", "tab-1").unwrap_err();
        assert!(root_err.to_string().contains("cannot close root tab"));

        // Closing child tab-2 succeeds and keeps tab-1 active
        let closed_child = mgr.remove_tab("checkout", "tab-2").unwrap();
        assert_eq!(closed_child.daemon_session_id, "daemon-child-2");
        assert!(!closed_child.session_closed);
        assert_eq!(closed_child.next_active_tab_id.as_deref(), Some("tab-1"));

        // Closing root tab-1 once it is the last tab removes the session cleanly
        let closed_last = mgr.remove_tab("checkout", "tab-1").unwrap();
        assert_eq!(closed_last.daemon_session_id, s1.daemon_session_id);
        assert!(closed_last.session_closed);
        assert!(mgr.list_tabs("checkout", false).is_err());

        // Drain all remaining sessions for shutdown hygiene
        let drained = mgr.drain_all_daemon_sessions();
        assert_eq!(drained.len(), 2);
        assert!(mgr.list_sessions(false).is_empty());
    }

    #[test]
    fn remove_session_orders_child_tabs_before_root() {
        let mut mgr = SessionManager::new(McpServerConfig::default());
        let s = mgr.create_session(Some("multi"), None, None, None).unwrap();
        mgr.add_tab("multi", "child-a".to_string(), "about:blank".to_string(), String::new())
            .unwrap();
        mgr.add_tab("multi", "child-b".to_string(), "about:blank".to_string(), String::new())
            .unwrap();

        let ids = mgr.remove_session("multi").unwrap();
        assert_eq!(ids, vec!["child-a", "child-b", s.daemon_session_id.as_str()]);
    }

    #[tokio::test]
    async fn bounded_stdin_line_reader_enforces_cap_and_recovers() {
        let input = b"hello\r\n0123456789abcdef\nnext-ok\ntail";
        let mut reader = BufReader::new(Cursor::new(input.as_slice()));

        assert_eq!(
            read_bounded_line(&mut reader, 10).await.unwrap(),
            BoundedLine::Line("hello".to_string())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 10).await.unwrap(),
            BoundedLine::TooLong
        );
        assert_eq!(
            read_bounded_line(&mut reader, 10).await.unwrap(),
            BoundedLine::Line("next-ok".to_string())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 10).await.unwrap(),
            BoundedLine::Line("tail".to_string())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 10).await.unwrap(),
            BoundedLine::Eof
        );
    }

    #[test]
    fn base64_and_mime_and_viewport_helpers() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");

        assert_eq!(detect_image_mime(b"\x89PNG\r\n\x1a\nrest"), "image/png");
        assert_eq!(detect_image_mime(b"RIFF\x00\x00\x00\x00WEBPdata"), "image/webp");
        assert_eq!(detect_image_mime(&[0xFF, 0xD8, 0xFF, 0xE0]), "image/jpeg");

        let vp_str = parse_viewport_arg(&json!("1440x900")).unwrap().unwrap();
        assert_eq!(vp_str.width, 1440);
        assert_eq!(vp_str.height, 900);

        let vp_obj = parse_viewport_arg(&json!({ "width": 800, "height": 600, "device_scale_factor": 2.0 }))
            .unwrap()
            .unwrap();
        assert_eq!(vp_obj.width, 800);
        assert_eq!(vp_obj.height, 600);
        assert_eq!(vp_obj.device_scale_factor, 2.0);
        assert!(parse_viewport_arg(&json!("0x600")).is_err());
    }

    #[test]
    fn mcp_v2_batch_url_and_wait_validation_enforces_bounds_and_schemes() {
        // Empty and oversized batch rejected
        assert!(parse_mcp_batch_steps(&json!({ "steps": [] }), None, None).is_err());
        let too_many: Vec<Value> = (0..33).map(|_| json!({ "action": "press", "key": "Tab" })).collect();
        assert!(parse_mcp_batch_steps(&json!({ "steps": too_many }), None, None).is_err());

        // Unsafe URL schemes rejected in both object and string steps
        assert!(
            parse_mcp_batch_steps(&json!({ "steps": [{ "action": "open", "url": "javascript:alert(1)" }] }), None, None)
                .is_err()
        );
        assert!(
            parse_mcp_batch_steps(&json!({ "steps": ["open file:///etc/passwd"] }), None, None)
                .is_err()
        );

        // Valid mixed steps succeed
        let (steps, want_snap) = parse_mcp_batch_steps(
            &json!({
                "steps": [
                    { "action": "open", "url": "http://127.0.0.1:3000/" },
                    { "action": "fill", "ref_or_selector": "#email", "value": "a@b.com" },
                    { "action": "click", "ref_or_selector": "#submit" },
                    { "action": "snap" }
                ]
            }),
            None,
            None,
        )
        .expect("valid batch");
        assert_eq!(steps.len(), 3);
        assert!(want_snap);

        // Wait bounds enforced
        assert!(parse_mcp_wait_opts(&json!({})).is_err());
        assert!(parse_mcp_wait_opts(&json!({ "text": "ok", "timeout_ms": 0 })).is_err());
        assert!(parse_mcp_wait_opts(&json!({ "text": "ok", "timeout_ms": 30_001 })).is_err());
        assert!(parse_mcp_wait_opts(&json!({ "ms": 30_001 })).is_err());
        let ok_wait = parse_mcp_wait_opts(&json!({ "text": "Ready", "timeout_ms": 5000 })).unwrap();
        assert_eq!(ok_wait.text.as_deref(), Some("Ready"));
        assert_eq!(ok_wait.timeout_ms, Some(5000));
    }
}
