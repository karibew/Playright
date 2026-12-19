use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Read as _};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use playright_daemon::config::RuntimePaths;
use playright_protocol::framing::{read_frame, write_frame, WireFormat};
use playright_protocol::{
    parse_batch_step, BatchStep, ClickOpts, Command, EngineKind, ErrorCode, EvalOpts, FillOpts,
    MouseButton, OpenOpts, PressOpts, ResponsePayload, ResponseStatus, RpcRequest, RpcResponse,
    SnapOpts, TelemetryEventKind, TypeOpts, ViewportConfig, WaitOpts, PROTOCOL_VERSION,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command as TokioCommand;

use crate::client::ClientStream;
use crate::explore_cmd::{parse_explore_audit_gates, validate_http_url};
use crate::fix_cmd::{
    execute_fix_in_dir, parse_error_location, path_contains_auth_dir, rank_suggestions,
    validate_workspace_spec_path, FixCmdOpts, HealReport, HealSuggestion, LivePlayrightVerifier,
    DEFAULT_MIN_CONFIDENCE, HEAL_FILENAME, HEAL_VERIFIED_FILENAME,
};
use crate::format::{format_response_human, redact_url_secrets};
use crate::test_runner::TestResultEvent;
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
    last_results_dir: Option<PathBuf>,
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
            last_results_dir: None,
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

/// Persistent reusable UDS/TCP connection to `playrightd` across MCP tool calls.
///
/// Uses cancellation-safe `take()`-then-restore ownership so any I/O error, EOF, framing
/// mismatch, or cancelled future immediately drops the stream instead of leaving unread bytes
/// in the socket buffer, and transparently performs a 1-retry reconnect if a cached idle
/// connection was closed by daemon restart or broken pipe.
struct DaemonConn {
    paths: RuntimePaths,
    stream: Option<ClientStream>,
    next_request_id: u64,
    connects_count: u64,
}

impl DaemonConn {
    fn new(paths: RuntimePaths) -> Self {
        Self {
            paths,
            stream: None,
            next_request_id: 1,
            connects_count: 0,
        }
    }

    fn paths(&self) -> &RuntimePaths {
        &self.paths
    }

    #[cfg(test)]
    fn connects_count(&self) -> u64 {
        self.connects_count
    }

    fn stream_looks_stale(stream: &ClientStream) -> bool {
        let mut probe = [0u8; 1];
        match stream {
            // Ok(0) = peer EOF; Ok(n>0) = unexpected unread bytes (out of sync); other Err = broken socket
            ClientStream::Unix(s) => {
                !matches!(s.try_read(&mut probe), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock)
            }
            ClientStream::Tcp(s) => {
                !matches!(s.try_read(&mut probe), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock)
            }
        }
    }

    async fn send_once(
        &mut self,
        session_id: &str,
        command: Command,
        auto_spawn: bool,
    ) -> Result<(RpcResponse, bool), (anyhow::Error, bool)> {
        let (mut stream, reused) = match self.stream.take() {
            Some(cached) if !Self::stream_looks_stale(&cached) => (cached, true),
            _ => match crate::client::connect(&self.paths, auto_spawn).await {
                Ok(fresh) => {
                    self.connects_count += 1;
                    (fresh, false)
                }
                Err(e) => return Err((e, false)),
            },
        };

        let req_id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);

        let req = RpcRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: req_id,
            session_id: session_id.to_string(),
            client_pid: Some(std::process::id()),
            command,
        };

        if let Err(e) = write_frame(&mut stream, WireFormat::MsgPack, &req).await {
            return Err((e.into(), reused));
        }

        let resp_opt: Option<RpcResponse> = match read_frame(&mut stream, WireFormat::MsgPack).await
        {
            Ok(r) => r,
            Err(e) => return Err((e.into(), reused)),
        };

        let Some(resp) = resp_opt else {
            return Err((
                anyhow::anyhow!("playrightd closed connection without response"),
                reused,
            ));
        };

        if resp.request_id != req_id {
            return Err((
                anyhow::anyhow!(
                    "daemon RPC framing request_id mismatch (expected {req_id}, got {})",
                    resp.request_id
                ),
                false,
            ));
        }

        self.stream = Some(stream);
        Ok((resp, reused))
    }

    async fn send(&mut self, session_id: &str, command: Command, auto_spawn: bool) -> anyhow::Result<RpcResponse> {
        let remote = crate::client::is_remote_configured();
        let effective_spawn = auto_spawn && !remote;
        let first = self.send_once(session_id, command.clone(), effective_spawn).await;
        match first {
            Ok((resp, _)) => {
                if effective_spawn
                    && resp.status == ResponseStatus::Error
                    && resp
                        .error
                        .as_ref()
                        .is_some_and(|e| e.code == ErrorCode::ProtocolVersionMismatch)
                {
                    self.stream = None;
                    let _ = crate::stop_daemon_cleanly(&self.paths).await;
                    return self
                        .send_once(session_id, command, true)
                        .await
                        .map(|(r, _)| r)
                        .map_err(|(e, _)| e);
                }
                Ok(resp)
            }
            // Cached persistent socket dropped between calls (daemon restart / EOF / broken pipe):
            // perform exactly 1 clean reconnect without losing framing sync.
            Err((_err, true)) => self
                .send_once(session_id, command, effective_spawn)
                .await
                .map(|(r, _)| r)
                .map_err(|(e, _)| e),
            Err((err, false)) => Err(err),
        }
    }

    async fn send_no_retry(
        &mut self,
        session_id: &str,
        command: Command,
        auto_spawn: bool,
    ) -> anyhow::Result<RpcResponse> {
        match self.send_once(session_id, command.clone(), auto_spawn).await {
            Ok((resp, _)) => Ok(resp),
            // If our cached socket hit EOF because the daemon restarted, reconnect once (still with auto_spawn=false).
            Err((_err, true)) => self
                .send_once(session_id, command, auto_spawn)
                .await
                .map(|(r, _)| r)
                .map_err(|(e, _)| e),
            Err((err, false)) => Err(err),
        }
    }
}

async fn send_command(
    conn: &mut DaemonConn,
    session_id: &str,
    command: Command,
    auto_spawn: bool,
) -> anyhow::Result<RpcResponse> {
    conn.send(session_id, command, auto_spawn).await
}

async fn send_command_no_retry(
    conn: &mut DaemonConn,
    session_id: &str,
    command: Command,
    auto_spawn: bool,
) -> anyhow::Result<RpcResponse> {
    conn.send_no_retry(session_id, command, auto_spawn).await
}

pub async fn run_mcp_stdio(paths: RuntimePaths, config: McpServerConfig) -> anyhow::Result<()> {
    let stdin = tokio::io::stdin();
    let mut reader = BufReader::new(stdin);
    let mut stdout = tokio::io::stdout();
    let mut sessions = SessionManager::new(config);
    let mut conn = DaemonConn::new(paths);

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
                        dispatch_jsonrpc_request(&mut conn, &mut sessions, &req).await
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
    cleanup_all_sessions(&mut conn, &mut sessions).await;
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

async fn cleanup_all_sessions(conn: &mut DaemonConn, sessions: &mut SessionManager) {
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
                conn,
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
    conn: &mut DaemonConn,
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
        } => match handle_tool_call(conn, sessions, &name, &arguments).await {
            Ok(content) => Some(jsonrpc_ok(id, json!({ "content": content }))),
            Err(e) => Some(jsonrpc_ok(
                id,
                json!({
                    "isError": true,
                    "content": [{ "type": "text", "text": redact_capsule_text(&e.to_string()) }]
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
    conn: &mut DaemonConn,
    sessions: &mut SessionManager,
    session_name: &str,
) -> anyhow::Result<String> {
    let (root_sid, engine, viewport, initialized) = sessions.root_init_info(session_name)?;
    if !initialized {
        let resp = send_command(
            conn,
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
    paths: &mut DaemonConn,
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

        // --- Native MCP E2E Test & Self-Healing Capsule Tools (#248 / #250) ---
        "test_run" => handle_mcp_test_run(paths.paths(), sessions, args).await,

        "test_get_failure_capsule" => {
            handle_mcp_get_failure_capsule(paths.paths(), sessions, args).await
        }

        "test_heal_and_verify" => {
            handle_mcp_test_heal_and_verify(paths.paths(), sessions, args).await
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

const MAX_CAPSULE_REPORT_BYTES: u64 = 32 * 1024 * 1024;
const MAX_CAPSULE_SOURCE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CAPSULE_SOM_BASE64_BYTES: u64 = 2 * 1024 * 1024;
const MAX_CAPSULE_ARIA_TEXT_BYTES: u64 = 64 * 1024;
const MAX_MCP_TEST_SPECS: usize = 64;

fn strip_ansi_sequences(input: &str) -> String {
    if !input.contains('\x1b') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn redact_auth_dir_paths(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    if !lower.contains(".auth") {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace()
            || matches!(
                bytes[i],
                b'"' | b'\'' | b'`' | b'(' | b')' | b'[' | b']' | b'<' | b'>' | b',' | b';'
            )
        {
            out.push(bytes[i] as char);
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(
                bytes[i],
                b'"' | b'\'' | b'`' | b'(' | b')' | b'[' | b']' | b'<' | b'>' | b',' | b';'
            )
        {
            i += 1;
        }
        if i == start {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        let token = &input[start..i];
        let tok_lower = token.to_ascii_lowercase();
        let has_auth_seg = tok_lower.starts_with(".auth/")
            || tok_lower.starts_with(".auth\\")
            || tok_lower == ".auth"
            || tok_lower.contains("/.auth/")
            || tok_lower.contains("\\.auth\\")
            || tok_lower.ends_with("/.auth")
            || tok_lower.ends_with("\\.auth");
        if has_auth_seg {
            out.push_str("[REDACTED_AUTH_PATH]");
        } else {
            out.push_str(token);
        }
    }
    out
}

/// Redacts inline multi-segment `Cookie: ...`, `Set-Cookie: ...`, `Authorization: ...`,
/// and `X-API-Key: ...` header values even when embedded mid-line.
fn redact_inline_cookie_and_auth_headers(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for (idx, line) in input.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&redact_inline_headers_on_line(line));
    }
    out
}

fn redact_inline_headers_on_line(line: &str) -> String {
    const HEADERS: &[&str] = &[
        "proxy-authorization",
        "authorization",
        "set-cookie",
        "x-api-key",
        "cookie",
    ];
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let boundary_ok = i == 0
            || !(bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'-' | b'_'));
        let mut matched_hdr: Option<usize> = None;
        if boundary_ok {
            for &hdr in HEADERS {
                if bytes[i..].len() > hdr.len()
                    && bytes[i..i + hdr.len()].eq_ignore_ascii_case(hdr.as_bytes())
                    && bytes[i + hdr.len()] == b':'
                {
                    matched_hdr = Some(hdr.len());
                    break;
                }
            }
        }
        if let Some(hlen) = matched_hdr {
            let after_colon = i + hlen + 1;
            out.push_str(&line[i..after_colon]);
            out.push_str(" [REDACTED]");
            // Consume until closing quote, newline, or brace/bracket delimiter (including `;` cookie chains!).
            let mut j = after_colon;
            while j < bytes.len() && !matches!(bytes[j], b'\r' | b'\n' | b'"' | b'\'' | b'}' | b']')
            {
                j += 1;
            }
            i = j;
            continue;
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_capsule_sensitive_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "cookies"
            | "set-cookie"
            | "x-api-key"
            | "api-key"
            | "api_key"
            | "apikey"
            | "secret"
            | "client_secret"
            | "clientsecret"
            | "password"
            | "passwd"
            | "passphrase"
            | "token"
            | "auth_token"
            | "authtoken"
            | "access_token"
            | "accesstoken"
            | "refresh_token"
            | "refreshtoken"
            | "id_token"
            | "private_key"
            | "privatekey"
            | "session_token"
            | "bearer"
    )
}

/// Redacts standard `sk-...` API keys (`>= 16` token chars after `sk-`) in addition to
/// vendor prefixes handled by `redact_ai_prompt_secrets`.
fn redact_generic_sk_keys(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let boundary_ok =
            i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'_' | b'-'));
        if boundary_ok && bytes[i..].starts_with(b"sk-") {
            let mut j = i + 3;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'_' | b'-'))
            {
                j += 1;
            }
            if j - (i + 3) >= 16 {
                out.push_str("[REDACTED_KEY]");
                i = j;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Mandatory `ADR-006` defense-in-depth secret redactor for MCP test & self-healing capsules.
pub(crate) fn redact_capsule_text(text: &str) -> String {
    let s0 = strip_ansi_sequences(text);
    let s1 = redact_auth_dir_paths(&s0);
    let s2 = redact_inline_cookie_and_auth_headers(&s1);
    let s3 = redact_generic_sk_keys(&s2);
    let s4 = redact_ai_prompt_secrets(&s3);
    redact_auth_dir_paths(&s4)
}

pub(crate) fn redact_capsule_json(v: Value) -> Value {
    match v {
        Value::String(s) => Value::String(redact_capsule_text(&s)),
        Value::Array(arr) => Value::Array(arr.into_iter().map(redact_capsule_json).collect()),
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, val) in map {
                if is_capsule_sensitive_key(&k) {
                    out.insert(k, Value::String("[REDACTED]".to_string()));
                } else {
                    out.insert(k, redact_capsule_json(val));
                }
            }
            Value::Object(out)
        }
        other => other,
    }
}

fn split_spec_target_suffix(raw: &str) -> (&str, Option<&str>) {
    if let Some((left, right)) = raw.rsplit_once(':') {
        if !right.is_empty() && right.chars().all(|c| c.is_ascii_digit()) {
            if let Some((left2, mid)) = left.rsplit_once(':') {
                if !mid.is_empty() && mid.chars().all(|c| c.is_ascii_digit()) {
                    let suffix_start = left2.len();
                    return (left2, Some(&raw[suffix_start..]));
                }
            }
            let suffix_start = left.len();
            return (left, Some(&raw[suffix_start..]));
        }
    }
    (raw, None)
}

fn validate_confined_subpath_no_escape(cwd_canon: &Path, raw: &str) -> anyhow::Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("path argument cannot be empty");
    }
    if trimmed.starts_with('-') || trimmed.contains('\0') {
        anyhow::bail!("invalid path '{trimmed}': must not start with '-' or contain NUL");
    }
    let rel_or_abs = Path::new(trimmed);
    if path_contains_auth_dir(rel_or_abs) {
        anyhow::bail!("refusing to access protected .auth directory");
    }

    let joined = if rel_or_abs.is_absolute() {
        rel_or_abs.to_path_buf()
    } else {
        cwd_canon.join(rel_or_abs)
    };

    // Lexical normalization rejecting `..` escape past `cwd_canon`, plus symlink checks on every existing prefix.
    let mut normalized = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    anyhow::bail!("path escapes workspace root");
                }
            }
            Component::Normal(seg) => {
                if seg.to_str().is_some_and(|s| s.eq_ignore_ascii_case(".auth")) {
                    anyhow::bail!("refusing to access protected .auth directory");
                }
                normalized.push(seg);
            }
        }
        if normalized.starts_with(cwd_canon) && normalized != cwd_canon {
            if let Ok(meta) = fs::symlink_metadata(&normalized) {
                if meta.file_type().is_symlink() {
                    anyhow::bail!("refusing to access symlink path '{}'", normalized.display());
                }
            }
        }
    }

    if !normalized.starts_with(cwd_canon) {
        anyhow::bail!("refusing to access path outside workspace root");
    }
    if normalized.exists() {
        let canon = fs::canonicalize(&normalized)
            .with_context(|| format!("failed to canonicalize '{}'", normalized.display()))?;
        if !canon.starts_with(cwd_canon) || path_contains_auth_dir(&canon) {
            anyhow::bail!("refusing to access path outside workspace root");
        }
        return Ok(canon);
    }
    Ok(normalized)
}

fn validate_mcp_spec_target(cwd_canon: &Path, raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.contains('\0') {
        anyhow::bail!("invalid spec target '{trimmed}'");
    }
    let (file_part, line_suffix) = split_spec_target_suffix(trimmed);
    let checked = validate_confined_subpath_no_escape(cwd_canon, file_part)?;
    let meta = fs::symlink_metadata(&checked)
        .with_context(|| format!("spec target '{}' does not exist", redact_capsule_text(file_part)))?;
    if meta.file_type().is_symlink() {
        anyhow::bail!("refusing symlinked spec target");
    }
    if !meta.file_type().is_file() && !meta.file_type().is_dir() {
        anyhow::bail!("spec target must be a regular file or directory inside workspace");
    }
    if meta.file_type().is_dir() && line_suffix.is_some() {
        anyhow::bail!("line filter cannot be applied to a directory target");
    }
    Ok(match line_suffix {
        Some(sfx) => format!("{}{sfx}", checked.display()),
        None => checked.display().to_string(),
    })
}

fn read_confined_regular_file(
    allowed_roots: &[&Path],
    raw_path: &Path,
    max_bytes: u64,
) -> anyhow::Result<(PathBuf, Vec<u8>)> {
    if path_contains_auth_dir(raw_path) {
        anyhow::bail!("refusing to read protected .auth path");
    }
    let meta = fs::symlink_metadata(raw_path)
        .with_context(|| format!("failed to stat '{}'", raw_path.display()))?;
    if meta.file_type().is_symlink() {
        anyhow::bail!("refusing to read symlink '{}'", raw_path.display());
    }
    if !meta.file_type().is_file() {
        anyhow::bail!("'{}' is not a regular file", raw_path.display());
    }
    if meta.len() > max_bytes {
        anyhow::bail!(
            "file '{}' exceeds max size of {max_bytes} bytes",
            raw_path.display()
        );
    }
    let canon = fs::canonicalize(raw_path)?;
    if path_contains_auth_dir(&canon) {
        anyhow::bail!("refusing to read protected .auth path");
    }
    if !allowed_roots.iter().any(|root| canon.starts_with(root)) {
        anyhow::bail!("refusing to read file outside workspace/runtime boundaries");
    }

    let mut open_opts = fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.custom_flags(libc::O_NOFOLLOW);
    }
    let f = open_opts.open(&canon)?;
    let mut buf = Vec::with_capacity(meta.len().min(max_bytes) as usize);
    f.take(max_bytes + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        anyhow::bail!("file exceeds max size of {max_bytes} bytes");
    }
    Ok((canon, buf))
}

fn rel_workspace_display(cwd_canon: &Path, raw: &str) -> String {
    let p = Path::new(raw);
    let resolved = if p.is_absolute() {
        fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
    } else {
        fs::canonicalize(cwd_canon.join(p)).unwrap_or_else(|_| cwd_canon.join(p))
    };
    let disp = resolved
        .strip_prefix(cwd_canon)
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| raw.replace('\\', "/"));
    redact_capsule_text(&disp)
}

pub(crate) fn compute_capsule_id(cwd_canon: &Path, ev: &TestResultEvent) -> String {
    let (fail_file, fail_line) =
        parse_error_location(ev.error_location.as_deref(), &ev.file, ev.line.max(1));
    let rel_file = rel_workspace_display(cwd_canon, &fail_file);
    let full_title = if ev.title_path.is_empty() {
        ev.title.clone()
    } else {
        ev.title_path.join(" > ")
    };
    let mut hasher = Sha256::new();
    hasher.update(rel_file.as_bytes());
    hasher.update(b"::");
    hasher.update(fail_line.to_string().as_bytes());
    hasher.update(b"::");
    hasher.update(full_title.as_bytes());
    hasher.update(b"::");
    hasher.update(ev.project_name.as_bytes());
    let digest = hasher.finalize();
    format!(
        "cap-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5]
    )
}

#[derive(Deserialize)]
struct RawResultsEnvelope {
    #[serde(default)]
    tests: Vec<TestResultEvent>,
}

fn parse_test_events_from_bytes(bytes: &[u8]) -> anyhow::Result<Vec<TestResultEvent>> {
    if let Ok(env) = serde_json::from_slice::<RawResultsEnvelope>(bytes) {
        if !env.tests.is_empty() || std::str::from_utf8(bytes).is_ok_and(|s| s.contains("\"tests\""))
        {
            return Ok(env.tests);
        }
    }
    if let Ok(arr) = serde_json::from_slice::<Vec<TestResultEvent>>(bytes) {
        return Ok(arr);
    }
    let text = std::str::from_utf8(bytes).context("results output is not valid UTF-8")?;
    if let (Some(start), Some(end)) = (text.find('{'), text.rfind('}')) {
        if end >= start {
            if let Ok(env) = serde_json::from_str::<RawResultsEnvelope>(&text[start..=end]) {
                return Ok(env.tests);
            }
        }
    }
    anyhow::bail!("could not parse PlayRight JSON test results")
}

async fn handle_mcp_test_run(
    paths: &RuntimePaths,
    sessions: &mut SessionManager,
    args: &Value,
) -> anyhow::Result<Vec<Value>> {
    let cwd = std::env::current_dir()?;
    let cwd_canon = fs::canonicalize(&cwd).unwrap_or(cwd);

    let mut targets: Vec<String> = Vec::new();
    if let Some(single) = args
        .get("spec")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        targets.push(validate_mcp_spec_target(&cwd_canon, single)?);
    }
    if let Some(arr) = args.get("specs").and_then(Value::as_array) {
        if arr.len() > MAX_MCP_TEST_SPECS {
            anyhow::bail!("'specs' exceeds maximum of {MAX_MCP_TEST_SPECS} targets");
        }
        for item in arr {
            let s = item
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("every item in 'specs' must be a string"))?;
            targets.push(validate_mcp_spec_target(&cwd_canon, s)?);
        }
    }

    let raw_out_dir = args
        .get("output_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("test-results");
    let output_dir = validate_confined_subpath_no_escape(&cwd_canon, raw_out_dir)?;

    let impacted = args
        .get("impacted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let base_ref = match args
        .get("base")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(b) => {
            if !impacted {
                anyhow::bail!("'base' requires 'impacted': true");
            }
            crate::impact::validate_git_base_ref(b)?;
            Some(b.to_string())
        }
        None => None,
    };

    let grep = match args
        .get("grep")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(g) => {
            if g.len() > 512 || g.contains('\0') {
                anyhow::bail!("invalid 'grep': must be <= 512 chars and contain no NUL bytes");
            }
            Some(g.to_string())
        }
        None => None,
    };

    let project = match args
        .get("project")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(p) => {
            if p.starts_with('-') || p.contains('\0') {
                anyhow::bail!("invalid 'project': must not start with '-' or contain NUL");
            }
            Some(p.to_string())
        }
        None => None,
    };

    let workers = match args.get("workers").and_then(Value::as_u64) {
        Some(w) if (1..=16).contains(&w) => Some(w),
        Some(w) => anyhow::bail!("'workers' must be between 1 and 16 (got {w})"),
        None => None,
    };
    let retries = match args.get("retries").and_then(Value::as_u64) {
        Some(r) if r <= 5 => Some(r),
        Some(r) => anyhow::bail!("'retries' must be between 0 and 5 (got {r})"),
        None => None,
    };
    let timeout_ms = match args.get("timeout_ms").and_then(Value::as_u64) {
        Some(t) if (100..=300_000).contains(&t) => Some(t),
        Some(t) => anyhow::bail!("'timeout_ms' must be between 100 and 300000 (got {t})"),
        None => None,
    };

    let exe = std::env::current_exe().context("failed to resolve playright executable")?;
    let mut cmd = TokioCommand::new(&exe);
    cmd.current_dir(&cwd_canon)
        .env("PLAYRIGHT_RUNTIME_DIR", &paths.runtime_dir)
        .arg("test")
        .arg("--json")
        .arg("--output")
        .arg(&output_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if let Some(ref g) = grep {
        cmd.arg(format!("--grep={g}"));
    }
    if let Some(ref p) = project {
        cmd.arg(format!("--project={p}"));
    }
    if impacted {
        cmd.arg("--impacted");
    }
    if let Some(ref b) = base_ref {
        cmd.arg(format!("--base={b}"));
    }
    if let Some(w) = workers {
        cmd.arg(format!("--workers={w}"));
    }
    if let Some(r) = retries {
        cmd.arg(format!("--retries={r}"));
    }
    if let Some(t) = timeout_ms {
        cmd.arg(format!("--timeout={t}"));
    }
    if !targets.is_empty() {
        cmd.arg("--");
        for t in &targets {
            cmd.arg(t);
        }
    }

    let started = Instant::now();
    let mut child = cmd.spawn().context("failed to spawn `playright test`")?;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut p) = stdout_pipe {
            let _ = p.read_to_end(&mut buf).await;
        }
        buf
    });
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut p) = stderr_pipe {
            let _ = p.read_to_end(&mut buf).await;
        }
        buf
    });

    let wall_budget =
        Duration::from_millis(timeout_ms.unwrap_or(60_000).saturating_add(30_000).clamp(5_000, 300_000));
    let exit_code = match tokio::time::timeout(wall_budget, child.wait()).await {
        Ok(Ok(status)) => status.code().unwrap_or(1),
        Ok(Err(e)) => anyhow::bail!("failed waiting on `playright test`: {e}"),
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            anyhow::bail!("`playright test` timed out after {}ms", wall_budget.as_millis());
        }
    };

    let stdout_bytes = stdout_task.await.unwrap_or_default();
    let stderr_bytes = stderr_task.await.unwrap_or_default();
    let duration_ms = started.elapsed().as_millis() as u64;
    sessions.last_results_dir = Some(output_dir.clone());

    let results_json_path = output_dir.join("results.json");
    let mut events = if results_json_path.is_file() {
        read_confined_regular_file(&[&cwd_canon], &results_json_path, MAX_CAPSULE_REPORT_BYTES)
            .and_then(|(_, b)| parse_test_events_from_bytes(&b))
            .or_else(|_| parse_test_events_from_bytes(&stdout_bytes))
            .unwrap_or_default()
    } else {
        parse_test_events_from_bytes(&stdout_bytes).unwrap_or_default()
    };

    for ev in &mut events {
        if ev.diagnosis.is_none() {
            ev.diagnosis = crate::flake_diagnosis::diagnose(ev);
        }
    }
    crate::fix_cmd::enrich_test_results(&mut events);

    // Aggregate retries per canonical test identity so flaky vs final failed counts are exact.
    let mut by_test: BTreeMap<(String, u32, Vec<String>, String), Vec<TestResultEvent>> =
        BTreeMap::new();
    for ev in events {
        let key = (
            ev.file.clone(),
            ev.line,
            ev.title_path.clone(),
            ev.project_name.clone(),
        );
        by_test.entry(key).or_default().push(ev);
    }

    let mut passed_cnt = 0usize;
    let mut failed_cnt = 0usize;
    let mut flaky_cnt = 0usize;
    let mut skipped_cnt = 0usize;
    let mut interrupted_cnt = 0usize;
    let mut failure_items: Vec<Value> = Vec::new();

    for (_, mut attempts) in by_test {
        attempts.sort_by_key(|a| a.retry);
        let saw_fail = attempts.iter().any(|a| a.status == "failed");
        let Some(last) = attempts.pop() else {
            continue;
        };
        let is_flaky = last.status == "flaky" || (saw_fail && last.status == "passed");
        if is_flaky {
            flaky_cnt += 1;
        } else if last.status == "passed" {
            passed_cnt += 1;
        } else if last.status == "skipped" {
            skipped_cnt += 1;
        } else if last.status == "interrupted" {
            interrupted_cnt += 1;
        } else {
            failed_cnt += 1;
        }

        if last.status == "failed" || is_flaky {
            let fail_source = if last.status == "failed" {
                &last
            } else {
                attempts
                    .iter()
                    .rev()
                    .find(|a| a.status == "failed")
                    .unwrap_or(&last)
            };
            let (fail_file, fail_line) = parse_error_location(
                fail_source.error_location.as_deref(),
                &fail_source.file,
                fail_source.line.max(1),
            );
            let rel_spec = rel_workspace_display(&cwd_canon, &fail_file);
            let title = if fail_source.title_path.is_empty() {
                fail_source.title.clone()
            } else {
                fail_source.title_path.join(" > ")
            };
            let cap_id = compute_capsule_id(&cwd_canon, fail_source);
            let err_first_line = fail_source
                .error_message
                .as_deref()
                .map(strip_ansi_sequences)
                .and_then(|m| m.lines().find(|l| !l.trim().is_empty()).map(str::to_string));
            let top_heal = fail_source.heal_suggestions.first();

            failure_items.push(json!({
                "capsule_id": cap_id,
                "spec": rel_spec,
                "line": fail_line,
                "pointer": format!("{rel_spec}:{fail_line}"),
                "test_title": title,
                "project": fail_source.project_name,
                "engine": fail_source.engine,
                "status": if is_flaky { "flaky" } else { last.status.as_str() },
                "retry": last.retry,
                "duration_ms": last.duration_ms,
                "error_summary": err_first_line,
                "diagnosis_category": fail_source.diagnosis.as_ref().map(|d| d.category.as_str()),
                "diagnosis_confidence": fail_source.diagnosis.as_ref().map(|d| d.confidence),
                "heal_suggestion_count": fail_source.heal_suggestions.len(),
                "top_heal_suggestion": top_heal.map(|s| s.locator_expr.as_str()),
            }));
        }
    }

    let total_cnt = passed_cnt + failed_cnt + flaky_cnt + skipped_cnt + interrupted_cnt;
    let stderr_note = if exit_code != 0 && total_cnt == 0 {
        let s = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
        (!s.is_empty()).then_some(s)
    } else {
        None
    };

    let payload = redact_capsule_json(json!({
        "ok": exit_code == 0 && failed_cnt == 0,
        "exit_code": exit_code,
        "duration_ms": duration_ms,
        "results_dir": rel_workspace_display(&cwd_canon, &output_dir.to_string_lossy()),
        "counts": {
            "total": total_cnt,
            "passed": passed_cnt,
            "failed": failed_cnt,
            "flaky": flaky_cnt,
            "skipped": skipped_cnt,
            "interrupted": interrupted_cnt
        },
        "failures": failure_items,
        "runner_error": stderr_note,
        "redacted": true
    }));

    Ok(text_content(serde_json::to_string_pretty(&payload)?))
}

async fn handle_mcp_get_failure_capsule(
    paths: &RuntimePaths,
    sessions: &SessionManager,
    args: &Value,
) -> anyhow::Result<Vec<Value>> {
    let cwd = std::env::current_dir()?;
    let cwd_canon = fs::canonicalize(&cwd).unwrap_or(cwd);
    let runtime_canon = fs::canonicalize(&paths.runtime_dir)
        .unwrap_or_else(|_| paths.runtime_dir.clone());

    let results_dir = match args
        .get("results_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => validate_confined_subpath_no_escape(&cwd_canon, raw)?,
        None => match sessions.last_results_dir.as_ref() {
            Some(prev) if prev.starts_with(&cwd_canon) && !path_contains_auth_dir(prev) => {
                prev.clone()
            }
            _ => validate_confined_subpath_no_escape(&cwd_canon, "test-results")?,
        },
    };

    let results_path = results_dir.join("results.json");
    let (_, raw_bytes) =
        read_confined_regular_file(&[&cwd_canon], &results_path, MAX_CAPSULE_REPORT_BYTES)
            .with_context(|| {
                format!(
                    "could not read test results at '{}' (run `test_run` first)",
                    rel_workspace_display(&cwd_canon, &results_path.to_string_lossy())
                )
            })?;
    let mut events = parse_test_events_from_bytes(&raw_bytes)?;
    let include_som_base64 = args
        .get("include_som_base64")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let capsule = build_failure_capsule_from_events(
        &cwd_canon,
        &runtime_canon,
        &results_dir,
        &mut events,
        args.get("capsule_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        args.get("spec")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        args.get("test_title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        include_som_base64,
    )?;

    Ok(text_content(serde_json::to_string_pretty(&capsule)?))
}

#[allow(clippy::too_many_arguments)]
fn build_failure_capsule_from_events(
    cwd_canon: &Path,
    runtime_canon: &Path,
    results_dir: &Path,
    events: &mut [TestResultEvent],
    want_capsule_id: Option<&str>,
    want_spec: Option<&str>,
    want_title: Option<&str>,
    include_som_base64: bool,
) -> anyhow::Result<Value> {
    if let Some(raw_spec) = want_spec {
        if raw_spec.starts_with('-') || raw_spec.contains('\0') {
            anyhow::bail!("invalid 'spec' argument");
        }
        let (file_part, _) = split_spec_target_suffix(raw_spec);
        let _ = validate_confined_subpath_no_escape(cwd_canon, file_part)?;
    }

    for ev in events.iter_mut() {
        if ev.diagnosis.is_none() {
            ev.diagnosis = crate::flake_diagnosis::diagnose(ev);
        }
    }
    crate::fix_cmd::enrich_test_results(events);

    let failed_candidates: Vec<&TestResultEvent> = events
        .iter()
        .filter(|e| matches!(e.status.as_str(), "failed" | "flaky" | "timedOut" | "timed_out"))
        .collect();
    if failed_candidates.is_empty() {
        anyhow::bail!("no failed or flaky tests found in results.json");
    }

    let (want_spec_rel, want_spec_line) = match want_spec {
        Some(raw) => {
            let (fp, sfx) = split_spec_target_suffix(raw);
            let line_num = sfx
                .and_then(|s| s.strip_prefix(':'))
                .and_then(|s| s.split(':').next())
                .and_then(|s| s.parse::<u32>().ok());
            (Some(rel_workspace_display(cwd_canon, fp)), line_num)
        }
        None => (None, None),
    };

    let chosen = failed_candidates
        .iter()
        .copied()
        .rev() // Prefer latest attempt when multiple retries exist
        .find(|ev| {
            if let Some(cid) = want_capsule_id {
                if compute_capsule_id(cwd_canon, ev) != cid {
                    return false;
                }
            }
            let (ev_file, ev_line) =
                parse_error_location(ev.error_location.as_deref(), &ev.file, ev.line.max(1));
            let ev_rel = rel_workspace_display(cwd_canon, &ev_file);
            if let Some(ref target_rel) = want_spec_rel {
                if &ev_rel != target_rel && !ev_rel.ends_with(target_rel.as_str()) {
                    return false;
                }
            }
            if let Some(target_ln) = want_spec_line {
                if ev_line != target_ln && ev.line != target_ln {
                    return false;
                }
            }
            if let Some(title_filter) = want_title {
                let full_title = if ev.title_path.is_empty() {
                    ev.title.clone()
                } else {
                    ev.title_path.join(" > ")
                };
                if !full_title
                    .to_ascii_lowercase()
                    .contains(&title_filter.to_ascii_lowercase())
                {
                    return false;
                }
            }
            true
        })
        .ok_or_else(|| anyhow::anyhow!("no failed test matched the requested capsule selector"))?;

    let capsule_id = compute_capsule_id(cwd_canon, chosen);
    let (fail_file, fail_line) =
        parse_error_location(chosen.error_location.as_deref(), &chosen.file, chosen.line.max(1));
    let rel_spec = rel_workspace_display(cwd_canon, &fail_file);
    let full_title = if chosen.title_path.is_empty() {
        chosen.title.clone()
    } else {
        chosen.title_path.join(" > ")
    };

    // 1. +/-5 lines of spec source context (strictly confined inside workspace root, non-symlink, no .auth)
    let source_context = build_spec_source_context(cwd_canon, &fail_file, fail_line);

    // 2. Clean ANSI-stripped error message & stack frames
    let (clean_error_msg, clean_stack) =
        split_clean_error_and_stack(chosen.error_message.as_deref().unwrap_or(""));

    // 3. Structured FlakeDiagnosis
    let diagnosis_val = chosen
        .diagnosis
        .as_ref()
        .map(|d| {
            json!({
                "category": d.category.as_str(),
                "confidence": d.confidence,
                "confidence_pct": d.confidence_pct(),
                "summary": d.summary,
                "evidence": d.evidence,
                "suggestion": d.suggestion,
            })
        })
        .unwrap_or(Value::Null);

    // 4. Ranked HealSuggestions (preferring persisted verified metadata from .playright-heal-verified.json / .playright-heal.json)
    let heal_suggestions = resolve_capsule_heal_suggestions(
        cwd_canon,
        results_dir,
        &fail_file,
        fail_line,
        chosen,
    );

    // 5. Redacted failed/pending network requests & console/runtime errors
    let telemetry = extract_capsule_telemetry(&chosen.telemetry_events);

    // 6. Confined Set-of-Mark WebP / ARIA snapshot / visual diff / trace artifacts
    let artifacts = collect_capsule_artifacts(
        cwd_canon,
        runtime_canon,
        chosen,
        include_som_base64,
    );

    Ok(redact_capsule_json(json!({
        "capsule_id": capsule_id,
        "spec": rel_spec,
        "line": fail_line,
        "test_line": chosen.line,
        "pointer": format!("{rel_spec}:{fail_line}"),
        "test_title": full_title,
        "project": chosen.project_name,
        "engine": chosen.engine,
        "status": chosen.status,
        "retry": chosen.retry,
        "duration_ms": chosen.duration_ms,
        "locator": chosen.locator,
        "expected": chosen.expected,
        "actual": chosen.actual,
        "source_context": source_context,
        "error": {
            "message": clean_error_msg,
            "stack": clean_stack,
        },
        "flake_diagnosis": diagnosis_val,
        "heal_suggestions": heal_suggestions,
        "telemetry": telemetry,
        "artifacts": artifacts,
        "redacted": true
    })))
}

fn build_spec_source_context(cwd_canon: &Path, raw_file: &str, target_line: u32) -> Value {
    let Ok(spec_path) = validate_workspace_spec_path(cwd_canon, raw_file) else {
        return Value::Null;
    };
    let Ok((_, bytes)) = read_confined_regular_file(&[cwd_canon], &spec_path, MAX_CAPSULE_SOURCE_BYTES)
    else {
        return Value::Null;
    };
    let Ok(content) = String::from_utf8(bytes) else {
        return Value::Null;
    };
    let all_lines: Vec<&str> = content
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    if all_lines.is_empty() {
        return Value::Null;
    }
    let total = all_lines.len() as u32;
    let clamped_target = target_line.clamp(1, total);
    let start_line = clamped_target.saturating_sub(5).max(1);
    let end_line = (clamped_target + 5).min(total);

    let mut window = Vec::with_capacity((end_line - start_line + 1) as usize);
    for ln in start_line..=end_line {
        let code = redact_capsule_text(all_lines[(ln - 1) as usize]);
        window.push(json!({
            "line": ln,
            "code": code,
            "is_target": ln == clamped_target,
        }));
    }

    json!({
        "file": rel_workspace_display(cwd_canon, &spec_path.to_string_lossy()),
        "target_line": clamped_target,
        "start_line": start_line,
        "end_line": end_line,
        "lines": window,
    })
}

fn split_clean_error_and_stack(raw_error: &str) -> (String, Vec<String>) {
    let clean = strip_ansi_sequences(raw_error);
    let mut msg_lines = Vec::new();
    let mut stack_lines = Vec::new();
    let mut in_stack = false;

    for raw_line in clean.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() && !in_stack && msg_lines.is_empty() {
            continue;
        }
        if trimmed.starts_with("at ") {
            in_stack = true;
            // Filter internal Node/Bun runtime noise while keeping user spec/helper stack frames.
            if !trimmed.contains("node:internal") {
                stack_lines.push(redact_capsule_text(trimmed));
            }
        } else if !in_stack {
            msg_lines.push(redact_capsule_text(raw_line.trim_end()));
        }
    }

    stack_lines.truncate(20);
    let message = redact_capsule_text(msg_lines.join("\n").trim());
    (message, stack_lines)
}

fn resolve_capsule_heal_suggestions(
    cwd_canon: &Path,
    results_dir: &Path,
    fail_file: &str,
    fail_line: u32,
    ev: &TestResultEvent,
) -> Vec<HealSuggestion> {
    let target_rel = rel_workspace_display(cwd_canon, fail_file);
    for candidate_name in [HEAL_VERIFIED_FILENAME, HEAL_FILENAME] {
        let p = results_dir.join(candidate_name);
        if let Ok((_, bytes)) = read_confined_regular_file(&[cwd_canon], &p, MAX_CAPSULE_REPORT_BYTES)
        {
            if let Ok(report) = serde_json::from_slice::<HealReport>(&bytes) {
                if let Some(entry) = report.entries.into_iter().find(|e| {
                    e.line == fail_line && rel_workspace_display(cwd_canon, &e.file) == target_rel
                }) {
                    if !entry.suggestions.is_empty() {
                        return entry.suggestions;
                    }
                }
            }
        }
    }

    if !ev.heal_suggestions.is_empty() {
        return ev.heal_suggestions.clone();
    }
    if let (Some(ref loc), Some(ref near)) = (&ev.locator, &ev.near_matches) {
        return rank_suggestions(loc, near);
    }
    Vec::new()
}

fn extract_capsule_telemetry(events: &[Value]) -> Value {
    let mut network_failures: Vec<Value> = Vec::new();
    let mut started: Vec<(Option<String>, String, String)> = Vec::new();
    let mut completed_ids: HashSet<String> = HashSet::new();
    let mut completed_urls: HashSet<(String, String)> = HashSet::new();
    let mut console_errors: Vec<Value> = Vec::new();

    for ev in events {
        let ts = ev.get("timestamp_ms").and_then(Value::as_u64);
        let kind = &ev["kind"];
        let kind_type = kind.get("type").and_then(Value::as_str).unwrap_or("");
        match kind_type {
            "http_failure" => {
                let status = kind.get("status").and_then(Value::as_u64).unwrap_or(0);
                let method = kind
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("GET")
                    .to_string();
                let url = kind
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if let Some(id) = kind.get("request_id").and_then(Value::as_str) {
                    completed_ids.insert(id.to_string());
                }
                completed_urls.insert((method.clone(), url.clone()));
                if network_failures.len() < 25 {
                    network_failures.push(json!({
                        "type": "http_failure",
                        "status": status,
                        "method": method,
                        "url": redact_capsule_text(&url),
                        "body_preview": kind.get("body_preview").and_then(Value::as_str).map(redact_capsule_text),
                        "timestamp_ms": ts,
                    }));
                }
            }
            "request_failed" => {
                let method = kind
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("GET")
                    .to_string();
                let url = kind
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let error_text = kind
                    .get("error_text")
                    .and_then(Value::as_str)
                    .unwrap_or("network error");
                if let Some(id) = kind.get("request_id").and_then(Value::as_str) {
                    completed_ids.insert(id.to_string());
                }
                completed_urls.insert((method.clone(), url.clone()));
                if network_failures.len() < 25 {
                    network_failures.push(json!({
                        "type": "request_failed",
                        "method": method,
                        "url": redact_capsule_text(&url),
                        "error_text": redact_capsule_text(error_text),
                        "timestamp_ms": ts,
                    }));
                }
            }
            "http_request" => {
                let method = kind
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("GET")
                    .to_string();
                let url = kind
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if let Some(id) = kind.get("request_id").and_then(Value::as_str) {
                    completed_ids.insert(id.to_string());
                }
                completed_urls.insert((method, url));
            }
            "request_started" => {
                let method = kind
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("GET")
                    .to_string();
                let url = kind
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let req_id = kind
                    .get("request_id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                started.push((req_id, method, url));
            }
            "console_error" | "uncaught_error" | "framework_error_overlay"
                if console_errors.len() < 25 =>
            {
                let msg = kind.get("message").and_then(Value::as_str).unwrap_or("");
                console_errors.push(json!({
                    "type": kind_type,
                    "message": redact_capsule_text(msg),
                    "framework": kind.get("framework").and_then(Value::as_str).map(redact_capsule_text),
                    "timestamp_ms": ts,
                }));
            }
            _ => {}
        }
    }

    let mut pending_requests: Vec<Value> = Vec::new();
    for (req_id, method, url) in started {
        let done = match req_id {
            Some(ref id) => completed_ids.contains(id),
            None => completed_urls.contains(&(method.clone(), url.clone())),
        };
        if !done && !url.is_empty() && pending_requests.len() < 15 {
            pending_requests.push(json!({
                "method": method,
                "url": redact_capsule_text(&url),
            }));
        }
    }

    json!({
        "network_failures": network_failures,
        "pending_requests": pending_requests,
        "console_errors": console_errors,
    })
}

fn detect_strict_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else {
        None
    }
}

fn collect_capsule_artifacts(
    cwd_canon: &Path,
    runtime_canon: &Path,
    ev: &TestResultEvent,
    include_som_base64: bool,
) -> Value {
    // Only `cache/frames` under `runtime_canon` is permitted for daemon-captured SoM WebP frames;
    // never expose `~/.playright/remote.token` or `~/.playright/profiles/*.json`!
    let frames_dir_canon = fs::canonicalize(runtime_canon.join("cache/frames")).ok();
    let workspace_only_roots = [cwd_canon];
    let mut som_allowed_roots: Vec<&Path> = vec![cwd_canon];
    if let Some(ref fdir) = frames_dir_canon {
        if fdir.starts_with(runtime_canon) && !path_contains_auth_dir(fdir) {
            som_allowed_roots.push(fdir.as_path());
        }
    }

    let resolve_artifact = |roots: &[&Path], raw: &str| -> Option<PathBuf> {
        if raw.trim().is_empty() || raw.contains('\0') {
            return None;
        }
        let p = Path::new(raw);
        let joined = if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd_canon.join(p)
        };
        if path_contains_auth_dir(&joined) {
            return None;
        }
        let meta = fs::symlink_metadata(&joined).ok()?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return None;
        }
        let canon = fs::canonicalize(&joined).ok()?;
        if path_contains_auth_dir(&canon) {
            return None;
        }
        roots
            .iter()
            .any(|root| canon.starts_with(root))
            .then_some(canon)
    };

    let format_artifact_path = |canon: &Path| -> String {
        if let Ok(rel) = canon.strip_prefix(cwd_canon) {
            redact_capsule_text(&rel.to_string_lossy().replace('\\', "/"))
        } else {
            redact_capsule_text(&canon.to_string_lossy())
        }
    };

    let mut som_webp_path: Option<String> = None;
    let mut som_mime_type: Option<&'static str> = None;
    let mut som_webp_base64: Option<String> = None;

    if let Some(ref raw_som) = ev.failure_som_path {
        if let Some(canon_som) = resolve_artifact(&som_allowed_roots, raw_som) {
            som_webp_path = Some(format_artifact_path(&canon_som));
            if include_som_base64 {
                if let Ok((_, bytes)) = read_confined_regular_file(
                    &som_allowed_roots,
                    &canon_som,
                    MAX_CAPSULE_SOM_BASE64_BYTES,
                ) {
                    if let Some(mime) = detect_strict_image_mime(&bytes) {
                        som_mime_type = Some(mime);
                        som_webp_base64 = Some(encode_base64(&bytes));
                    }
                }
            }
        }
    }

    let mut aria_snapshot_path: Option<String> = None;
    let mut aria_snapshot_text: Option<String> = None;
    let mut trace_path: Option<String> = None;
    let mut safe_attachments: Vec<Value> = Vec::new();

    for att in &ev.attachments {
        let Some(ref raw_p) = att.path else {
            continue;
        };
        let Some(canon_att) = resolve_artifact(&workspace_only_roots, raw_p) else {
            continue;
        };
        let formatted_p = format_artifact_path(&canon_att);
        let name_lc = att.name.to_ascii_lowercase();
        if name_lc.contains("trace") && trace_path.is_none() {
            trace_path = Some(formatted_p.clone());
        }
        if (name_lc.contains("aria") || name_lc.contains("dom")) && aria_snapshot_path.is_none() {
            aria_snapshot_path = Some(formatted_p.clone());
            if let Ok((_, bytes)) = read_confined_regular_file(
                &workspace_only_roots,
                &canon_att,
                MAX_CAPSULE_ARIA_TEXT_BYTES,
            ) {
                if let Ok(txt) = String::from_utf8(bytes) {
                    aria_snapshot_text = Some(redact_capsule_text(&txt));
                }
            }
        }
        safe_attachments.push(json!({
            "name": redact_capsule_text(&att.name),
            "content_type": redact_capsule_text(&att.content_type),
            "path": formatted_p,
        }));
    }

    let visual_diff_paths = ev
        .diff_paths
        .as_ref()
        .and_then(|dp| serde_json::to_value(dp).ok())
        .and_then(|v| {
            let obj = v.as_object()?;
            let mut safe = serde_json::Map::new();
            for (k, val) in obj {
                if let Some(s) = val.as_str() {
                    if let Some(c) = resolve_artifact(&workspace_only_roots, s) {
                        safe.insert(k.clone(), Value::String(format_artifact_path(&c)));
                    }
                }
            }
            (!safe.is_empty()).then_some(Value::Object(safe))
        })
        .unwrap_or(Value::Null);

    json!({
        "som_webp_path": som_webp_path,
        "som_mime_type": som_mime_type,
        "som_webp_base64": som_webp_base64,
        "aria_snapshot_path": aria_snapshot_path,
        "aria_snapshot": aria_snapshot_text,
        "trace_path": trace_path,
        "visual_diff_paths": visual_diff_paths,
        "attachments": safe_attachments,
    })
}

async fn handle_mcp_test_heal_and_verify(
    paths: &RuntimePaths,
    sessions: &mut SessionManager,
    args: &Value,
) -> anyhow::Result<Vec<Value>> {
    let cwd = std::env::current_dir()?;
    let cwd_canon = fs::canonicalize(&cwd).unwrap_or(cwd);

    let dry_run = args
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let min_confidence = match args.get("min_confidence").and_then(Value::as_f64) {
        Some(c) if c.is_finite() && (0.0..=1.0).contains(&c) => c,
        Some(c) => anyhow::bail!("'min_confidence' must be between 0.0 and 1.0 (got {c})"),
        None => DEFAULT_MIN_CONFIDENCE,
    };
    let timeout_ms = match args.get("timeout_ms").and_then(Value::as_u64) {
        Some(t) if (500..=120_000).contains(&t) => Some(t),
        Some(t) => anyhow::bail!("'timeout_ms' must be between 500 and 120000 (got {t})"),
        None => Some(30_000),
    };

    let results_dir = match args
        .get("results_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => validate_confined_subpath_no_escape(&cwd_canon, raw)?,
        None => match sessions.last_results_dir.as_ref() {
            Some(prev) if prev.starts_with(&cwd_canon) && !path_contains_auth_dir(prev) => {
                prev.clone()
            }
            _ => validate_confined_subpath_no_escape(&cwd_canon, "test-results")?,
        },
    };

    let raw_spec = args
        .get("spec")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (report_arg, filter_spec): (Option<String>, Option<PathBuf>) = match raw_spec {
        Some(raw) => {
            if raw.starts_with('-') || raw.contains('\0') {
                anyhow::bail!("invalid 'spec' argument");
            }
            let (file_part, _) = split_spec_target_suffix(raw);
            let checked = validate_confined_subpath_no_escape(&cwd_canon, file_part)?;
            let meta = fs::symlink_metadata(&checked)
                .with_context(|| format!("target '{}' does not exist", redact_capsule_text(file_part)))?;
            if meta.file_type().is_symlink() {
                anyhow::bail!("refusing symlinked target");
            }
            let is_json = checked
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("json"));
            if is_json {
                (Some(checked.to_string_lossy().to_string()), None)
            } else {
                // If no heal entry exists yet for this spec, run an automatic bootstrap test pass
                // so an AI agent can heal + verify a regression in ONE MCP tool call!
                let heal_path = results_dir.join(HEAL_FILENAME);
                let has_entry_for_spec = read_confined_regular_file(
                    &[&cwd_canon],
                    &heal_path,
                    MAX_CAPSULE_REPORT_BYTES,
                )
                .ok()
                .and_then(|(_, b)| serde_json::from_slice::<HealReport>(&b).ok())
                .is_some_and(|rep| {
                    let target_rel = rel_workspace_display(&cwd_canon, &checked.to_string_lossy());
                    rep.entries
                        .iter()
                        .any(|e| rel_workspace_display(&cwd_canon, &e.file) == target_rel)
                });
                if !has_entry_for_spec {
                    let _ = handle_mcp_test_run(
                        paths,
                        sessions,
                        &json!({
                            "spec": rel_workspace_display(&cwd_canon, &checked.to_string_lossy()),
                            "retries": 0,
                            "workers": 1,
                            "timeout_ms": timeout_ms.unwrap_or(30_000),
                            "output_dir": rel_workspace_display(&cwd_canon, &results_dir.to_string_lossy()),
                        }),
                    )
                    .await;
                }
                (
                    Some(heal_path.to_string_lossy().to_string()),
                    Some(checked),
                )
            }
        }
        None => (
            Some(results_dir.join(HEAL_FILENAME).to_string_lossy().to_string()),
            None,
        ),
    };

    let fix_opts = FixCmdOpts {
        path: report_arg,
        filter_spec,
        apply: !dry_run,
        dry_run,
        verify: true,
        timeout_ms,
        min_confidence,
        json: true,
    };

    let cwd_for_fix = cwd_canon.clone();
    let rt_dir = paths.runtime_dir.clone();
    let (summary, _) = tokio::task::spawn_blocking(move || {
        let mut verifier = LivePlayrightVerifier {
            runtime_dir: Some(rt_dir),
        };
        execute_fix_in_dir(&cwd_for_fix, &fix_opts, &mut verifier)
    })
    .await
    .context("heal verification worker panicked")??;

    let mut diff = String::new();
    let mut total_attempts = 0usize;
    for item in &summary.fixes {
        total_attempts = total_attempts.saturating_add(item.attempts.unwrap_or(0));
        if item.verified == Some(true) {
            let rel = rel_workspace_display(&cwd_canon, &item.file);
            diff.push_str(&format!("--- {rel}\n+++ {rel}\n@@ -{},1 +{},1 @@\n", item.line, item.line));
            if let Some(ref before) = item.before_line {
                diff.push('-');
                diff.push_str(before);
                diff.push('\n');
            }
            if let Some(ref after) = item.after_line {
                diff.push('+');
                diff.push_str(after);
                diff.push('\n');
            }
        }
    }

    let payload = redact_capsule_json(json!({
        "healed": summary.verified_count > 0,
        "verified": summary.verified_count > 0 && summary.verification_failed_count == 0,
        "applied": summary.applied,
        "dry_run": dry_run,
        "diff": diff,
        "attempts": total_attempts,
        "verified_count": summary.verified_count,
        "applied_count": summary.applied_count,
        "verification_failed_count": summary.verification_failed_count,
        "skipped_count": summary.skipped_count,
        "fixes": summary.fixes,
        "redacted": true
    }));

    Ok(text_content(serde_json::to_string_pretty(&payload)?))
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
    let (chunks, remainder) = input.as_chunks::<3>();
    for chunk in chunks {
        let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(n & 0x3f) as usize] as char);
    }
    match remainder {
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
        },
        {
            "name": "test_run",
            "description": "Run @crewkit/playright E2E specs (targeted spec/spec:line, --grep, or --impacted) against warm playrightd and return a secret-redacted JSON summary with pass/fail/flaky counts and per-failure capsule_id pointers.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "spec": { "type": "string", "description": "Optional workspace-relative spec path or spec.ts:line target" },
                    "specs": {
                        "type": "array",
                        "items": { "type": "string" },
                        "maxItems": 64,
                        "description": "Optional list of workspace-relative spec paths or spec.ts:line targets"
                    },
                    "grep": { "type": "string", "description": "Optional regex filter matching test titles" },
                    "project": { "type": "string", "description": "Optional PlayRight config project name" },
                    "impacted": { "type": "boolean", "description": "Run only specs impacted by current git changes" },
                    "base": { "type": "string", "description": "Optional git base ref when impacted=true" },
                    "workers": { "type": "integer", "minimum": 1, "maximum": 16 },
                    "retries": { "type": "integer", "minimum": 0, "maximum": 5 },
                    "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 300000 },
                    "output_dir": { "type": "string", "description": "Optional workspace-relative output directory (default: 'test-results')" }
                }
            }
        },
        {
            "name": "test_get_failure_capsule",
            "description": "Retrieve a secret-redacted (ADR-006) structured Failure Capsule for a failed or flaky test, including +/-5 lines of spec source context, clean error/stack, FlakeDiagnosis, ranked HealSuggestions, network/console telemetry, and Set-of-Mark WebP / ARIA snapshot artifact references.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "capsule_id": { "type": "string", "description": "Capsule ID ('cap-...') returned by test_run" },
                    "spec": { "type": "string", "description": "Optional workspace-relative spec path or spec.ts:line filter when capsule_id is omitted" },
                    "test_title": { "type": "string", "description": "Optional test title filter when capsule_id is omitted" },
                    "results_dir": { "type": "string", "description": "Optional workspace-relative results directory (defaults to last test_run output_dir or 'test-results')" },
                    "include_som_base64": { "type": "boolean", "description": "Include base64-encoded Set-of-Mark WebP screenshot when present and <= 2 MiB (default: false)" }
                }
            }
        },
        {
            "name": "test_heal_and_verify",
            "description": "Run closed-loop self-healing (`playright fix --verify`) on a failing spec or heal report against warm playrightd, atomically rolling back unverified candidates and returning { healed, verified, applied, diff, attempts }.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "spec": { "type": "string", "description": "Optional workspace-relative spec file or heal report JSON path" },
                    "dry_run": { "type": "boolean", "description": "Verify candidate heals live against playrightd and restore original file bytes afterward (default: false)" },
                    "min_confidence": { "type": "number", "minimum": 0.0, "maximum": 1.0, "description": "Minimum confidence threshold (default: 0.75)" },
                    "timeout_ms": { "type": "integer", "minimum": 500, "maximum": 120000, "description": "Per-test verification timeout in milliseconds (default: 30000)" },
                    "results_dir": { "type": "string", "description": "Optional workspace-relative results directory containing .playright-heal.json" }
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
            "test_run",
            "test_get_failure_capsule",
            "test_heal_and_verify",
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

    #[tokio::test]
    async fn persistent_uds_connection_reuses_socket_and_reconnects_on_drop() {
        use playright_protocol::framing::read_handshake;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::net::UnixListener;

        let tmp_dir = std::env::temp_dir().join(format!(
            "pr-mcp-uds-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        let paths = RuntimePaths::from_root(tmp_dir.clone());
        let listener = UnixListener::bind(&paths.socket_path).unwrap();
        let accepted_conns = Arc::new(AtomicUsize::new(0));
        let accepted_clone = Arc::clone(&accepted_conns);

        let server_task = tokio::spawn(async move {
            // Connection #1: handle 2 sequential RPCs on the SAME socket, then close to simulate daemon restart!
            let (mut s1, _) = listener.accept().await.unwrap();
            accepted_clone.fetch_add(1, Ordering::SeqCst);
            let fmt1 = read_handshake(&mut s1).await.unwrap();
            assert_eq!(fmt1, WireFormat::MsgPack);
            for _ in 0..2 {
                let req: RpcRequest = read_frame(&mut s1, fmt1).await.unwrap().unwrap();
                let resp = RpcResponse {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: req.request_id,
                    session_id: req.session_id,
                    status: ResponseStatus::Ok,
                    elapsed_ms: 1,
                    data: Some(ResponsePayload::Pong),
                    telemetry_delta: None,
                    error: None,
                    telemetry_total_recorded: None,
                    page_url: None,
                };
                write_frame(&mut s1, fmt1, &resp).await.unwrap();
            }
            drop(s1);

            // Connection #2: accept transparent reconnect and serve RPC #3 cleanly!
            let (mut s2, _) = listener.accept().await.unwrap();
            accepted_clone.fetch_add(1, Ordering::SeqCst);
            let fmt2 = read_handshake(&mut s2).await.unwrap();
            let req3: RpcRequest = read_frame(&mut s2, fmt2).await.unwrap().unwrap();
            let resp3 = RpcResponse {
                protocol_version: PROTOCOL_VERSION,
                request_id: req3.request_id,
                session_id: req3.session_id,
                status: ResponseStatus::Ok,
                elapsed_ms: 1,
                data: Some(ResponsePayload::Pong),
                telemetry_delta: None,
                error: None,
                telemetry_total_recorded: None,
                page_url: None,
            };
            write_frame(&mut s2, fmt2, &resp3).await.unwrap();
        });

        let mut conn = DaemonConn::new(paths);
        // RPC 1 opens connection #1
        let r1 = conn.send("s1", Command::Ping, false).await.unwrap();
        assert_eq!(r1.status, ResponseStatus::Ok);
        assert_eq!(conn.connects_count(), 1);

        // RPC 2 reuses connection #1 (connects_count remains 1!)
        let r2 = conn.send("s1", Command::Ping, false).await.unwrap();
        assert_eq!(r2.status, ResponseStatus::Ok);
        assert_eq!(conn.connects_count(), 1);

        // Wait briefly for server to drop s1 so idle socket sees EOF, then verify RPC 3 reconnects cleanly!
        tokio::time::sleep(Duration::from_millis(25)).await;
        let r3 = conn.send("s1", Command::Ping, false).await.unwrap();
        assert_eq!(r3.status, ResponseStatus::Ok);
        assert_eq!(conn.connects_count(), 2);

        server_task.await.unwrap();
        assert_eq!(accepted_conns.load(Ordering::SeqCst), 2);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn failure_capsule_redacts_adr006_secrets_and_enforces_workspace_confinement() {
        let base = std::env::temp_dir().join(format!(
            "pr-mcp-cap-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ws = base.join("ws");
        let rt = base.join("rt");
        let outside = base.join("outside-secret.txt");
        fs::create_dir_all(ws.join("tests")).unwrap();
        fs::create_dir_all(ws.join("test-results")).unwrap();
        fs::create_dir_all(ws.join("trials/demo/.auth")).unwrap();
        fs::create_dir_all(rt.join("cache/frames")).unwrap();
        fs::create_dir_all(rt.join("profiles")).unwrap();
        fs::write(&outside, "TOP_SECRET_OUTSIDE").unwrap();
        fs::write(rt.join("remote.token"), "deadbeef256bitsecrettoken0123456789").unwrap();
        fs::write(rt.join("profiles/admin.json"), "{\"cookies\":[{\"value\":\"PROFILE_SECRET\"}]}").unwrap();
        fs::write(ws.join("trials/demo/.auth/user.json"), "{\"cookie\":\"raw_auth_secret\"}").unwrap();

        let ws_canon = fs::canonicalize(&ws).unwrap();
        let rt_canon = fs::canonicalize(&rt).unwrap();

        // Confinement checks: reject traversal, leading '-', and `.auth` paths
        assert!(validate_confined_subpath_no_escape(&ws_canon, "../outside-secret.txt").is_err());
        assert!(validate_confined_subpath_no_escape(&ws_canon, "--flag-injection").is_err());
        assert!(validate_confined_subpath_no_escape(&ws_canon, "trials/demo/.auth/user.json").is_err());

        // Quoted multi-cookie redaction regression test (Finding #2)
        let quoted_cookie = redact_capsule_text(
            "\"Cookie: a=1; session=SECRET_COOKIE_VAL\" and \"Set-Cookie: a=1; sid=SECRET_SID_VAL\"",
        );
        assert!(!quoted_cookie.contains("SECRET_COOKIE_VAL"), "leaked quoted cookie: {quoted_cookie}");
        assert!(!quoted_cookie.contains("SECRET_SID_VAL"), "leaked quoted set-cookie: {quoted_cookie}");

        let bearer_tok = concat!("tok_live_", "SuperSecretBearer999");
        let cookie_secret = concat!("sid=", "UltraSecretSessionCookie777");
        let api_key = concat!("sk-", "LiveApiKeySecret1234567890");
        let url_secret = concat!("url_tok_", "QuerySecret555");

        let spec_src = format!(
            "import {{ test }} from '@crewkit/playright';\n\
             // line 2\n\
             test('checkout auth', async ({{ page }}) => {{\n\
               await page.goto('https://app.example.com/pay?api_key={url_secret}');\n\
               await page.getByRole('button', {{ name: 'Old Pay' }}).click();\n\
               // line 6 after\n\
             }});\n"
        );
        let spec_file = ws_canon.join("tests/checkout.spec.ts");
        fs::write(&spec_file, spec_src).unwrap();

        let som_path = rt_canon.join("cache/frames/som-1.webp");
        fs::write(&som_path, b"RIFF\x10\x00\x00\x00WEBPVP8 ").unwrap();
        let non_image_in_frames = rt_canon.join("cache/frames/not-an-image.txt");
        fs::write(&non_image_in_frames, b"NOT_AN_IMAGE_SECRET").unwrap();
        let aria_path = ws_canon.join("test-results/aria.txt");
        fs::write(
            &aria_path,
            format!("- button \"Pay Now\"\n- note \"Authorization: Bearer {bearer_tok}\""),
        )
        .unwrap();

        let mut events = vec![TestResultEvent {
            event_type: "test_result".to_string(),
            file: spec_file.to_string_lossy().to_string(),
            line: 3,
            title: "checkout auth".to_string(),
            title_path: vec!["Checkout".to_string(), "checkout auth".to_string()],
            project_name: "chromium".to_string(),
            engine: "chromium".to_string(),
            status: "failed".to_string(),
            retry: 0,
            duration_ms: 95,
            error_message: Some(format!(
                "\x1b[31mError: Element not found using Authorization: Bearer {bearer_tok} and Cookie: {cookie_secret}; theme=dark (loaded trials/demo/.auth/user.json) key={api_key}\x1b[0m\n    at {spec_file_disp}:5:14",
                spec_file_disp = spec_file.display()
            )),
            error_location: Some(format!("{}:5:14", spec_file.display())),
            locator: Some("getByRole('button', { name: 'Old Pay' })".to_string()),
            expected: None,
            actual: None,
            near_matches: Some(vec![crate::test_runner::NearMatchMeta {
                ref_id: 1,
                role: "button".to_string(),
                name: "Pay Now".to_string(),
                test_id: Some("pay-now".to_string()),
                placeholder: None,
            }]),
            heal_suggestions: Vec::new(),
            failure_som_path: Some(som_path.to_string_lossy().to_string()),
            diff_paths: None,
            telemetry_events: vec![
                json!({
                    "timestamp_ms": 100,
                    "kind": {
                        "type": "http_failure",
                        "status": 401,
                        "method": "POST",
                        "url": format!("https://api.example.com/charge?token={url_secret}"),
                        "body_preview": format!("Set-Cookie: {cookie_secret}; HttpOnly")
                    }
                }),
                json!({
                    "timestamp_ms": 105,
                    "kind": {
                        "type": "request_started",
                        "request_id": "req-pending-1",
                        "method": "GET",
                        "url": format!("https://api.example.com/poll?access_token={url_secret}")
                    }
                }),
                json!({
                    "timestamp_ms": 110,
                    "kind": {
                        "type": "console_error",
                        "message": format!("API failed with key {api_key} and Bearer {bearer_tok}")
                    }
                }),
            ],
            attachments: vec![
                crate::test_runner::TestAttachmentMeta {
                    name: "aria-snapshot".to_string(),
                    content_type: "text/plain".to_string(),
                    path: Some(aria_path.to_string_lossy().to_string()),
                },
                // Attempted outside-workspace & .auth attachments MUST be dropped!
                crate::test_runner::TestAttachmentMeta {
                    name: "outside-leak".to_string(),
                    content_type: "text/plain".to_string(),
                    path: Some(outside.to_string_lossy().to_string()),
                },
                // Attempted runtime secret exfiltration (remote.token / profiles/*.json) MUST be blocked!
                crate::test_runner::TestAttachmentMeta {
                    name: "aria-remote-token".to_string(),
                    content_type: "text/plain".to_string(),
                    path: Some(rt_canon.join("remote.token").to_string_lossy().to_string()),
                },
                crate::test_runner::TestAttachmentMeta {
                    name: "auth-leak".to_string(),
                    content_type: "application/json".to_string(),
                    path: Some(
                        ws_canon
                            .join("trials/demo/.auth/user.json")
                            .to_string_lossy()
                            .to_string(),
                    ),
                },
            ],
            repeat_each_index: 0,
            diagnosis: None,
            visited_routes: Vec::new(),
        }];

        let cap = build_failure_capsule_from_events(
            &ws_canon,
            &rt_canon,
            &ws_canon.join("test-results"),
            &mut events,
            None,
            Some("tests/checkout.spec.ts"),
            None,
            true,
        )
        .unwrap();

        assert_eq!(cap["redacted"], true);
        assert_eq!(cap["spec"], "tests/checkout.spec.ts");
        assert_eq!(cap["line"], 5);
        assert_eq!(cap["pointer"], "tests/checkout.spec.ts:5");
        assert!(cap["source_context"]["lines"].as_array().unwrap().len() >= 6);
        assert!(cap["flake_diagnosis"]["category"].as_str().is_some());
        assert!(!cap["heal_suggestions"].as_array().unwrap().is_empty());
        assert_eq!(cap["telemetry"]["network_failures"].as_array().unwrap().len(), 1);
        assert_eq!(cap["telemetry"]["pending_requests"].as_array().unwrap().len(), 1);
        assert_eq!(cap["telemetry"]["console_errors"].as_array().unwrap().len(), 1);
        assert!(cap["artifacts"]["som_webp_base64"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(cap["artifacts"]["aria_snapshot"].as_str().is_some_and(|s| s.contains("Pay Now")));
        // Outside-workspace, runtime root (remote.token), and .auth attachments must have been filtered out!
        assert_eq!(cap["artifacts"]["attachments"].as_array().unwrap().len(), 1);

        // Verify failure_som_path pointing at remote.token, profiles/admin.json, or non-image file NEVER leaks base64!
        for bad_som in [
            rt_canon.join("remote.token"),
            rt_canon.join("profiles/admin.json"),
            non_image_in_frames.clone(),
        ] {
            events[0].failure_som_path = Some(bad_som.to_string_lossy().to_string());
            let bad_cap = build_failure_capsule_from_events(
                &ws_canon,
                &rt_canon,
                &ws_canon.join("test-results"),
                &mut events,
                None,
                Some("tests/checkout.spec.ts"),
                None,
                true,
            )
            .unwrap();
            assert!(
                bad_cap["artifacts"]["som_webp_base64"].is_null(),
                "must refuse base64 encoding for {}: {}",
                bad_som.display(),
                bad_cap["artifacts"]
            );
            if bad_som != non_image_in_frames {
                assert!(
                    bad_cap["artifacts"]["som_webp_path"].is_null(),
                    "must reject runtime secret path {}",
                    bad_som.display()
                );
            }
        }

        let serialized = serde_json::to_string_pretty(&cap).unwrap();
        for forbidden in [
            bearer_tok,
            "SuperSecretBearer999",
            cookie_secret,
            "UltraSecretSessionCookie777",
            api_key,
            "LiveApiKeySecret1234567890",
            url_secret,
            "QuerySecret555",
            "trials/demo/.auth/user.json",
            "TOP_SECRET_OUTSIDE",
            "deadbeef256bitsecrettoken0123456789",
            "PROFILE_SECRET",
        ] {
            assert!(
                !serialized.contains(forbidden),
                "capsule leaked secret `{forbidden}`:\n{serialized}"
            );
        }

        let _ = fs::remove_dir_all(&base);
    }
}
