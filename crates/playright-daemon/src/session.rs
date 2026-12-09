use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::{Duration, Instant};

use globset::Glob;
use playright_cdp::{
    build_hibernation_init_script, build_hibernation_restore_dom_js,
    discover_chrome_binary_for_mode, ChromiumEngine, ChromiumLaunchConfig,
};
use playright_engine::process_mem::single_process_rss_bytes;
use playright_engine::{
    ActionPointResult, BrowserEngine, CaptureOptions, ContextOptions, CookieRecord, EngineContext,
    EngineError, EnginePage, EngineRawEvent, HibernatedTabState, InteractiveElementRaw,
    LifecycleState, OriginStorageSnapshot, ScrollSnapshot,
};
use playright_protocol::{
    BatchStep, ContextCapsule, DaemonStatus, DiffEnginesOpts, ElementLayoutDrift,
    ElementRefSummary, EngineDiffCapsule, EngineKind, ErrorCode, HistoryDirection, MouseButton,
    RpcError, ScrollDirection, SessionSummary, TabLifecycleState, TelemetryDelta, TelemetryEvent,
    TelemetryEventKind, ViewportConfig,
};
use playright_webkit::WebKitEngine;
use tokio::sync::{Mutex, Notify, RwLock};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::auth::{load_profile, now_unix_ms, save_profile, AuthProfile};
use crate::config::{PlayRightConfig, RuntimePaths};
use crate::recorder::{ActionLogEntry, RecordedActionKind};
use crate::settle::wait_for_smart_settle;

const TELEMETRY_RING_CAPACITY: usize = 512;

#[derive(Debug, Clone)]
pub struct RefTarget {
    pub ref_id: u32,
    pub backend_node_id: Option<i64>,
    pub role: String,
    pub name: String,
    pub fallback_css: String,
    pub last_center: (f64, f64),
}

#[derive(Debug)]
pub struct TelemetryBuffer {
    pub events: VecDeque<TelemetryEvent>,
    pub next_seq: u64,
    pub last_delivered_seq: u64,
    pub total_dropped: u64,
    pub current_url: Option<String>,
    pub crashed: bool,
}

impl Default for TelemetryBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl TelemetryBuffer {
    pub fn new() -> Self {
        Self {
            events: VecDeque::with_capacity(TELEMETRY_RING_CAPACITY),
            next_seq: 1,
            last_delivered_seq: 0,
            total_dropped: 0,
            current_url: None,
            crashed: false,
        }
    }

    pub fn push(&mut self, kind: TelemetryEventKind) {
        if self.events.len() >= TELEMETRY_RING_CAPACITY {
            self.events.pop_front();
            self.total_dropped += 1;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.events.push_back(TelemetryEvent {
            seq,
            timestamp_ms: now_unix_ms(),
            kind,
        });
    }

    pub fn reset_dropped(&mut self) {
        self.total_dropped = 0;
    }

    pub fn drain_delta(&mut self) -> TelemetryDelta {
        let mut out = Vec::new();
        for ev in &self.events {
            if ev.seq > self.last_delivered_seq {
                // Only surface notable delta events automatically (errors, warnings, >=400 HTTP, overlays, dialogs)
                let notable = matches!(
                    ev.kind,
                    TelemetryEventKind::ConsoleError { .. }
                        | TelemetryEventKind::ConsoleWarn { .. }
                        | TelemetryEventKind::UncaughtError { .. }
                        | TelemetryEventKind::HttpFailure { .. }
                        | TelemetryEventKind::RequestFailed { .. }
                        | TelemetryEventKind::FrameworkErrorOverlay { .. }
                        | TelemetryEventKind::Dialog { .. }
                );
                if notable {
                    out.push(ev.clone());
                }
            }
        }
        if let Some(last) = self.events.back() {
            self.last_delivered_seq = last.seq;
        }
        let dropped = std::mem::take(&mut self.total_dropped);
        TelemetryDelta {
            events: out,
            total_dropped: dropped,
        }
    }
}

pub struct LiveSessionHandles {
    pub context: Arc<dyn EngineContext>,
    pub page: Arc<dyn EnginePage>,
    pub _event_task: JoinHandle<()>,
    pub engine_epoch: u64,
}

#[derive(Debug, Clone)]
pub struct SessionMetaSnapshot {
    pub session_id: String,
    pub engine: EngineKind,
    pub state: TabLifecycleState,
    pub pinned: bool,
    pub url: String,
    pub title: String,
    pub viewport: ViewportConfig,
    pub last_used: Instant,
    pub auth_profile: Option<String>,
    pub last_frame_path: Option<String>,
}

#[derive(Clone)]
pub struct SessionFastHandle {
    pub meta: Arc<StdRwLock<SessionMetaSnapshot>>,
    pub telemetry: Arc<Mutex<TelemetryBuffer>>,
}

pub struct SessionEntry {
    pub session_id: String,
    pub parent_session_id: Option<String>,
    pub child_sessions: Vec<String>,
    pub allow_popups: bool,
    pub engine_kind: EngineKind,
    pub state: TabLifecycleState,
    pub pinned: bool,
    pub last_used: Instant,
    pub auth_profile: Option<String>,
    pub viewport: ViewportConfig,
    pub url: String,
    pub title: String,
    pub ref_map: HashMap<u32, RefTarget>,
    pub last_elements: Vec<InteractiveElementRaw>,
    pub telemetry: Arc<Mutex<TelemetryBuffer>>,
    pub meta: Arc<StdRwLock<SessionMetaSnapshot>>,
    pub action_log: Vec<ActionLogEntry>,
    pub frame_counter: u64,
    pub last_frame_path: Option<String>,
    pub last_frame_w: Option<u32>,
    pub last_frame_h: Option<u32>,
    pub last_frame_bytes: Option<u64>,
    pub dirty_live_state_warning: bool,
    pub hibernated_file: PathBuf,
    pub live: Option<LiveSessionHandles>,
}

impl SessionEntry {
    pub fn new(session_id: String, paths: &RuntimePaths, viewport: ViewportConfig) -> Self {
        let meta = Arc::new(StdRwLock::new(SessionMetaSnapshot {
            session_id: session_id.clone(),
            engine: EngineKind::Chromium,
            state: TabLifecycleState::Cold,
            pinned: false,
            url: "about:blank".to_string(),
            title: String::new(),
            viewport: viewport.clone(),
            last_used: Instant::now(),
            auth_profile: None,
            last_frame_path: None,
        }));
        Self {
            hibernated_file: paths.hibernated_dir.join(format!("{session_id}.msgpack")),
            session_id,
            parent_session_id: None,
            child_sessions: Vec::new(),
            allow_popups: false,
            engine_kind: EngineKind::Chromium,
            state: TabLifecycleState::Cold,
            pinned: false,
            last_used: Instant::now(),
            auth_profile: None,
            viewport,
            url: "about:blank".to_string(),
            title: String::new(),
            ref_map: HashMap::new(),
            last_elements: Vec::new(),
            telemetry: Arc::new(Mutex::new(TelemetryBuffer::new())),
            meta,
            action_log: Vec::new(),
            frame_counter: 0,
            last_frame_path: None,
            last_frame_w: None,
            last_frame_h: None,
            last_frame_bytes: None,
            dirty_live_state_warning: false,
            live: None,
        }
    }

    pub fn fast_handle(&self) -> SessionFastHandle {
        SessionFastHandle {
            meta: Arc::clone(&self.meta),
            telemetry: Arc::clone(&self.telemetry),
        }
    }

    pub fn sync_meta(&self) {
        if let Ok(mut m) = self.meta.write() {
            m.engine = self.engine_kind;
            m.state = self.state;
            m.pinned = self.pinned;
            m.url = self.url.clone();
            m.title = self.title.clone();
            m.viewport = self.viewport.clone();
            m.last_used = self.last_used;
            m.auth_profile = self.auth_profile.clone();
            m.last_frame_path = self.last_frame_path.clone();
        }
    }

    pub fn record_action(&mut self, kind: RecordedActionKind, url_before: String, url_after: String) {
        if !self.session_id.starts_with("test-") {
            self.action_log.push(ActionLogEntry {
                kind,
                url_before,
                url_after,
            });
        }
    }
}

pub struct DaemonState {
    pub paths: RuntimePaths,
    pub config: PlayRightConfig,
    pub chromium_engine: Arc<RwLock<Option<Arc<ChromiumEngine>>>>,
    pub webkit_engine: Arc<RwLock<Option<Arc<WebKitEngine>>>>,
    pub chromium_epoch: AtomicU64,
    pub webkit_epoch: AtomicU64,
    pub sessions: Arc<Mutex<HashMap<String, Arc<Mutex<SessionEntry>>>>>,
    pub fast_sessions: Arc<RwLock<HashMap<String, SessionFastHandle>>>,
    pub route_pages: Arc<RwLock<HashMap<String, Arc<dyn EnginePage>>>>,
    pub route_contexts: Arc<RwLock<HashMap<String, Arc<dyn EngineContext>>>>,
    pub next_lease_id: AtomicU64,
    pub capacity_lock: Mutex<()>,
    pub start_time: Instant,
    pub last_activity: Arc<Mutex<Instant>>,
    pub shutdown_notify: Arc<Notify>,
}

#[derive(Debug, Clone, Default)]
pub struct CodedAppErrorDetails {
    pub failed_step_index: Option<usize>,
    pub near_matches: Option<Vec<ElementRefSummary>>,
    pub snapshot_path: Option<String>,
    pub expected: Option<String>,
    pub actual: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CodedAppError {
    pub code: ErrorCode,
    pub message: String,
    pub retryable: bool,
    pub details: Option<Box<CodedAppErrorDetails>>,
}

impl CodedAppError {
    pub fn from_engine(err: EngineError) -> Self {
        Self {
            code: err.code(),
            message: err.to_string(),
            retryable: err.retryable(),
            details: None,
        }
    }

    pub fn simple(code: ErrorCode, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code,
            message: message.into(),
            retryable,
            details: None,
        }
    }

    pub fn with_details(
        code: ErrorCode,
        message: impl Into<String>,
        retryable: bool,
        details: CodedAppErrorDetails,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            retryable,
            details: Some(Box::new(details)),
        }
    }

    pub fn details_mut(&mut self) -> &mut CodedAppErrorDetails {
        self.details
            .get_or_insert_with(|| Box::new(CodedAppErrorDetails::default()))
    }

    pub fn into_rpc(self) -> RpcError {
        let details = self.details.map(|d| *d).unwrap_or_default();
        RpcError {
            code: self.code,
            message: self.message,
            failed_step_index: details.failed_step_index,
            near_matches: details.near_matches,
            snapshot_path: details.snapshot_path,
            expected: details.expected,
            actual: details.actual,
            retryable: self.retryable,
        }
    }
}

impl DaemonState {
    pub fn new(paths: RuntimePaths, config: PlayRightConfig) -> Self {
        let mut initial_sessions = HashMap::new();
        let mut initial_fast = HashMap::new();
        if let Ok(entries) = std::fs::read_dir(&paths.hibernated_dir) {
            for item in entries.flatten() {
                let p = item.path();
                if p.extension().and_then(|s| s.to_str()) != Some("msgpack") {
                    continue;
                }
                let Some(sid) = p.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if playright_protocol::validate_session_id(sid).is_err() {
                    continue;
                }
                let mut entry = SessionEntry::new(
                    sid.to_string(),
                    &paths,
                    config.engines.chromium.default_viewport.clone(),
                );
                if let Ok(bytes) = std::fs::read(&p) {
                    if let Ok(st) = rmp_serde::from_slice::<HibernatedTabState>(&bytes) {
                        entry.url = st.url;
                        entry.title = st.title;
                        entry.engine_kind = st.engine;
                        entry.viewport = st.viewport;
                        entry.auth_profile = st.auth_profile;
                        entry.last_frame_path = st.last_som_screenshot_path;
                        entry.dirty_live_state_warning = st.dirty_live_state_warning;
                        entry.state = TabLifecycleState::Cold;
                        entry.sync_meta();
                        initial_fast.insert(sid.to_string(), entry.fast_handle());
                        initial_sessions.insert(sid.to_string(), Arc::new(Mutex::new(entry)));
                    }
                }
            }
        }
        Self {
            paths,
            config,
            chromium_engine: Arc::new(RwLock::new(None)),
            webkit_engine: Arc::new(RwLock::new(None)),
            chromium_epoch: AtomicU64::new(1),
            webkit_epoch: AtomicU64::new(1),
            sessions: Arc::new(Mutex::new(initial_sessions)),
            fast_sessions: Arc::new(RwLock::new(initial_fast)),
            route_pages: Arc::new(RwLock::new(HashMap::new())),
            route_contexts: Arc::new(RwLock::new(HashMap::new())),
            next_lease_id: AtomicU64::new(1),
            capacity_lock: Mutex::new(()),
            start_time: Instant::now(),
            last_activity: Arc::new(Mutex::new(Instant::now())),
            shutdown_notify: Arc::new(Notify::new()),
        }
    }

    pub fn engine_epoch_for(&self, kind: EngineKind) -> u64 {
        match kind {
            EngineKind::Chromium => self.chromium_epoch.load(Ordering::Acquire),
            EngineKind::WebKit => self.webkit_epoch.load(Ordering::Acquire),
        }
    }

    pub async fn get_fast_session(&self, session_id: &str) -> Option<SessionFastHandle> {
        self.fast_sessions.read().await.get(session_id).cloned()
    }

    pub async fn touch_activity(&self) {
        *self.last_activity.lock().await = Instant::now();
    }

    pub async fn ensure_engine_for(
        &self,
        kind: EngineKind,
    ) -> Result<Arc<dyn BrowserEngine>, CodedAppError> {
        match kind {
            EngineKind::Chromium => {
                let eng = self.ensure_chromium_engine().await?;
                Ok(eng as Arc<dyn BrowserEngine>)
            }
            EngineKind::WebKit => {
                let eng = self.ensure_webkit_engine().await?;
                Ok(eng as Arc<dyn BrowserEngine>)
            }
        }
    }

    pub async fn ensure_chromium_engine(&self) -> Result<Arc<ChromiumEngine>, CodedAppError> {
        {
            let guard = self.chromium_engine.read().await;
            if let Some(eng) = guard.as_ref() {
                if let Ok(h) = eng.health_check().await {
                    if h.alive {
                        return Ok(Arc::clone(eng));
                    }
                }
            }
        }

        let mut guard = self.chromium_engine.write().await;
        if let Some(eng) = guard.as_ref() {
            if let Ok(h) = eng.health_check().await {
                if h.alive {
                    return Ok(Arc::clone(eng));
                }
            }
            warn!("Chromium engine is no longer alive; restarting and demoting active Chromium sessions to COLD");
            self.chromium_epoch.fetch_add(1, Ordering::AcqRel);
            self.demote_live_for_engine(EngineKind::Chromium).await;
            let _ = eng.shutdown().await;
            *guard = None;
        }

        let bin = discover_chrome_binary_for_mode(
            &self.paths.runtime_dir,
            &self.config.engines.chromium.binary_path,
            self.config.engines.chromium.headless,
        )
        .map_err(CodedAppError::from_engine)?;

        let launch_cfg = ChromiumLaunchConfig {
            binary_path: bin,
            user_data_dir: self.paths.chrome_profile_dir.clone(),
            headless: self.config.engines.chromium.headless,
            renderer_process_limit: self.config.engines.chromium.renderer_process_limit,
            js_max_old_space_mb: self.config.engines.chromium.js_max_old_space_mb,
            gpu_mem_available_mb: self.config.engines.chromium.gpu_mem_available_mb,
        };

        let eng = ChromiumEngine::launch(launch_cfg, self.config.memory.prewarmed_contexts)
            .await
            .map_err(CodedAppError::from_engine)?;
        info!(
            "Chromium engine started (pid={})",
            eng.health_check().await.ok().and_then(|h| h.pid).unwrap_or(0)
        );
        *guard = Some(Arc::clone(&eng));
        Ok(eng)
    }

    pub async fn ensure_webkit_engine(&self) -> Result<Arc<WebKitEngine>, CodedAppError> {
        {
            let guard = self.webkit_engine.read().await;
            if let Some(eng) = guard.as_ref() {
                if let Ok(h) = eng.health_check().await {
                    if h.alive {
                        return Ok(Arc::clone(eng));
                    }
                }
            }
        }

        let mut guard = self.webkit_engine.write().await;
        if let Some(eng) = guard.as_ref() {
            if let Ok(h) = eng.health_check().await {
                if h.alive {
                    return Ok(Arc::clone(eng));
                }
            }
            warn!("WebKit engine is no longer alive; restarting and demoting active WebKit sessions to COLD");
            self.webkit_epoch.fetch_add(1, Ordering::AcqRel);
            self.demote_live_for_engine(EngineKind::WebKit).await;
            let _ = eng.shutdown().await;
            *guard = None;
        }

        let eng = WebKitEngine::launch(&self.paths.runtime_dir)
            .await
            .map_err(CodedAppError::from_engine)?;
        info!(
            "WebKit native engine started (pid={})",
            eng.health_check().await.ok().and_then(|h| h.pid).unwrap_or(0)
        );
        *guard = Some(Arc::clone(&eng));
        Ok(eng)
    }

    async fn demote_live_for_engine(&self, kind: EngineKind) {
        let items: Vec<(String, Arc<Mutex<SessionEntry>>)> = {
            self.sessions
                .lock()
                .await
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };
        for (sid, arc) in items {
            // Non-blocking try_lock guarantees no deadlock if a caller already holds `entry` lock;
            // callers re-check `live.engine_epoch != self.engine_epoch_for(...)` when re-entering.
            let Ok(mut entry) = arc.try_lock() else {
                self.route_pages.write().await.remove(&sid);
                self.route_contexts.write().await.remove(&sid);
                continue;
            };
            if entry.engine_kind == kind {
                if let Some(live) = entry.live.take() {
                    live._event_task.abort();
                }
                self.route_pages.write().await.remove(&sid);
                self.route_contexts.write().await.remove(&sid);
                entry.state = TabLifecycleState::Cold;
                entry.sync_meta();
            }
        }
    }

    pub fn effective_max_hot_tabs(&self) -> usize {
        let base = self.config.memory.max_hot_tabs.max(1);
        if !self.config.memory.respect_macos_memory_pressure {
            return base;
        }
        match macos_vm_pressure_level() {
            2 => base.min((base / 2).max(2)), // WARN
            4 => 1,                           // CRITICAL
            _ => base,
        }
    }

    pub async fn get_or_create_session(&self, session_id: &str) -> Arc<Mutex<SessionEntry>> {
        let mut map = self.sessions.lock().await;
        if let Some(existing) = map.get(session_id) {
            return Arc::clone(existing);
        }
        let mut entry = SessionEntry::new(
            session_id.to_string(),
            &self.paths,
            self.config.engines.chromium.default_viewport.clone(),
        );
        // Check if an orphaned cold state checkpoint exists on disk
        if entry.hibernated_file.exists() {
            if let Ok(bytes) = std::fs::read(&entry.hibernated_file) {
                if let Ok(state) = rmp_serde::from_slice::<HibernatedTabState>(&bytes) {
                    entry.url = state.url;
                    entry.title = state.title;
                    entry.engine_kind = state.engine;
                    entry.viewport = state.viewport;
                    entry.auth_profile = state.auth_profile;
                    entry.last_frame_path = state.last_som_screenshot_path;
                    entry.dirty_live_state_warning = state.dirty_live_state_warning;
                    entry.state = TabLifecycleState::Cold;
                }
            }
        }
        entry.sync_meta();
        let fast = entry.fast_handle();
        let arc = Arc::new(Mutex::new(entry));
        map.insert(session_id.to_string(), Arc::clone(&arc));
        self.fast_sessions
            .write()
            .await
            .insert(session_id.to_string(), fast);
        arc
    }

    pub async fn get_or_create_session_checked(
        &self,
        session_id: &str,
    ) -> Result<Arc<Mutex<SessionEntry>>, CodedAppError> {
        {
            let map = self.sessions.lock().await;
            if let Some(existing) = map.get(session_id) {
                return Ok(Arc::clone(existing));
            }
            if self.config.daemon.max_sessions > 0
                && map.len() >= self.config.daemon.max_sessions
            {
                return Err(CodedAppError::simple(
                    ErrorCode::EngineUnavailable,
                    format!(
                        "max_sessions limit ({}) reached; close an existing session first",
                        self.config.daemon.max_sessions
                    ),
                    true,
                ));
            }
        }
        Ok(self.get_or_create_session(session_id).await)
    }

    /// Evicts oldest non-pinned Frozen/Hot sessions to Cold until live count < effective_max_hot_tabs.
    pub async fn ensure_hot_capacity(&self, exclude_session: &str) -> Result<(), CodedAppError> {
        let critical_pressure = self.config.memory.respect_macos_memory_pressure
            && macos_vm_pressure_level() == 4;
        let cap = self.effective_max_hot_tabs();

        loop {
            let candidates: Vec<(String, Arc<Mutex<SessionEntry>>)> = {
                let map = self.sessions.lock().await;
                map.iter()
                    .filter(|(sid, _)| sid.as_str() != exclude_session)
                    .map(|(sid, arc)| (sid.clone(), Arc::clone(arc)))
                    .collect()
            };

            let mut busy_active_count = 0usize;
            type VictimCandidate = (String, bool, bool, Instant, Arc<Mutex<SessionEntry>>);
            let mut live_meta: Vec<VictimCandidate> = Vec::new();
            for (sid, arc) in candidates {
                let Ok(entry) = arc.try_lock() else {
                    // Only count busy sessions that ALREADY hold a live Hot/Frozen browser context,
                    // never Cold sessions concurrently waiting to enter `capacity_lock`.
                    if let Some(fast) = self.fast_sessions.read().await.get(&sid) {
                        if let Ok(m) = fast.meta.read() {
                            if matches!(m.state, TabLifecycleState::Hot | TabLifecycleState::Frozen) {
                                busy_active_count += 1;
                            }
                        }
                    }
                    continue;
                };
                if matches!(
                    entry.state,
                    TabLifecycleState::Hot | TabLifecycleState::Frozen
                ) && entry.live.is_some()
                {
                    let is_frozen = entry.state == TabLifecycleState::Frozen;
                    live_meta.push((
                        sid,
                        entry.pinned,
                        is_frozen,
                        entry.last_used,
                        Arc::clone(&arc),
                    ));
                }
            }

            if (busy_active_count + live_meta.len()) < cap {
                return Ok(());
            }

            // Prefer evicting non-pinned Frozen tabs first, then oldest non-pinned Hot tabs;
            // under CRITICAL VM pressure, also allow evicting idle non-test pinned tabs.
            let victim = live_meta
                .iter()
                .filter(|(_, pinned, _, _, _)| !*pinned)
                .min_by_key(|(_, _, is_frozen, last_used, _)| (!*is_frozen, *last_used))
                .cloned()
                .or_else(|| {
                    if critical_pressure {
                        live_meta
                            .into_iter()
                            .filter(|(sid, _, _, _, _)| !sid.starts_with("test-"))
                            .min_by_key(|(_, _, is_frozen, last_used, _)| (!*is_frozen, *last_used))
                    } else {
                        None
                    }
                });

            let Some((victim_id, _, _, _, victim_arc)) = victim else {
                return Ok(());
            };

            let Ok(mut victim_entry) = victim_arc.try_lock() else {
                continue;
            };
            debug!("LRU evicting session '{victim_id}' to COLD");
            self.dehydrate_entry(&mut victim_entry).await;
        }
    }

    pub async fn dehydrate_entry(&self, entry: &mut SessionEntry) {
        if let Some(live) = entry.live.take() {
            let cookies = live.context.get_cookies().await.unwrap_or_default();
            let (origin_storage, scroll_state, form_drafts, dirty_warn) = live
                .page
                .capture_page_state()
                .await
                .unwrap_or_else(|_| (Vec::new(), ScrollSnapshot::default(), Vec::new(), false));
            let url = live
                .page
                .current_url()
                .await
                .unwrap_or_else(|_| entry.url.clone());
            let title = live
                .page
                .current_title()
                .await
                .unwrap_or_else(|_| entry.title.clone());

            entry.url = url.clone();
            entry.title = title.clone();
            entry.dirty_live_state_warning = dirty_warn;

            let state = HibernatedTabState {
                schema_version: 1,
                session_id: entry.session_id.clone(),
                tab_id: live.page.page_id().to_string(),
                engine: entry.engine_kind,
                url,
                title,
                viewport: entry.viewport.clone(),
                auth_profile: entry.auth_profile.clone(),
                cookies,
                origin_storage,
                scroll_state,
                form_drafts,
                extra_headers: BTreeMap::new(),
                last_raw_screenshot_path: None,
                last_som_screenshot_path: entry.last_frame_path.clone(),
                dirty_live_state_warning: dirty_warn,
                hibernated_at_unix_ms: now_unix_ms(),
            };

            if let Ok(bytes) = rmp_serde::to_vec_named(&state) {
                let tmp = entry.hibernated_file.with_extension("tmp");
                let wrote = write_private_file(&tmp, &bytes).is_ok();
                if wrote {
                    let _ = std::fs::rename(&tmp, &entry.hibernated_file);
                }
            }

            live._event_task.abort();
            let _ = live.context.dispose().await;
        }
        self.route_pages.write().await.remove(&entry.session_id);
        self.route_contexts.write().await.remove(&entry.session_id);
        entry.state = TabLifecycleState::Cold;
        entry.sync_meta();
    }

    pub async fn spawn_live_handles(
        ctx: Arc<dyn EngineContext>,
        telemetry: Arc<Mutex<TelemetryBuffer>>,
        engine_epoch: u64,
    ) -> Result<LiveSessionHandles, CodedAppError> {
        let page: Arc<dyn EnginePage> = Arc::from(
            ctx.primary_page()
                .await
                .map_err(CodedAppError::from_engine)?,
        );
        let mut rx = page.subscribe_events();
        let tel = telemetry.clone();
        let event_task = tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(EngineRawEvent::Telemetry(kind)) => {
                        tel.lock().await.push(kind);
                    }
                    Ok(EngineRawEvent::FrameNavigated { url }) => {
                        tel.lock().await.current_url = Some(url);
                    }
                    Ok(EngineRawEvent::TargetCrashed { reason }) => {
                        let mut guard = tel.lock().await;
                        guard.crashed = true;
                        guard.push(TelemetryEventKind::UncaughtError {
                            message: format!("Target crashed: {reason}"),
                        });
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        Ok(LiveSessionHandles {
            context: ctx,
            page,
            _event_task: event_task,
            engine_epoch,
        })
    }

    pub async fn install_child_context(
        &self,
        parent_sid: &str,
        engine: EngineKind,
        viewport: ViewportConfig,
        auth_profile: Option<String>,
        ctx: Box<dyn EngineContext>,
    ) -> Result<String, CodedAppError> {
        let mut root_parent_sid = parent_sid.to_string();
        for _ in 0..16 {
            let p_arc_opt = { self.sessions.lock().await.get(&root_parent_sid).cloned() };
            let Some(p_arc) = p_arc_opt else {
                break;
            };
            let next_parent = { p_arc.lock().await.parent_session_id.clone() };
            match next_parent {
                Some(gp) if gp != root_parent_sid => root_parent_sid = gp,
                _ => break,
            }
        }

        let lease_num = self.next_lease_id.fetch_add(1, Ordering::Relaxed);
        let child_sid = format!("test-{lease_num}");
        let ctx_arc: Arc<dyn EngineContext> = Arc::from(ctx);

        let arc = match self.get_or_create_session_checked(&child_sid).await {
            Ok(a) => a,
            Err(e) => {
                let _ = ctx_arc.dispose().await;
                return Err(e);
            }
        };

        let cap_guard = self.capacity_lock.lock().await;
        if let Err(e) = self.ensure_hot_capacity(&child_sid).await {
            drop(cap_guard);
            let _ = ctx_arc.dispose().await;
            self.close_session(&child_sid).await;
            return Err(e);
        }

        let engine_epoch = self.engine_epoch_for(engine);
        let mut entry = arc.lock().await;
        entry.parent_session_id = Some(root_parent_sid.clone());
        entry.allow_popups = true;
        entry.engine_kind = engine;
        entry.pinned = true;
        entry.viewport = viewport;
        entry.auth_profile = auth_profile;

        let live = match Self::spawn_live_handles(
            Arc::clone(&ctx_arc),
            entry.telemetry.clone(),
            engine_epoch,
        )
        .await
        {
            Ok(l) => l,
            Err(e) => {
                drop(entry);
                drop(cap_guard);
                let _ = ctx_arc.dispose().await;
                self.close_session(&child_sid).await;
                return Err(e);
            }
        };

        let _ = live.page.set_allow_popups(true).await;
        self.route_pages
            .write()
            .await
            .insert(child_sid.clone(), Arc::clone(&live.page));
        self.route_contexts
            .write()
            .await
            .insert(child_sid.clone(), ctx_arc);
        if let Ok(u) = live.page.current_url().await {
            entry.url = u;
        }
        entry.state = TabLifecycleState::Hot;
        entry.live = Some(live);
        entry.sync_meta();
        drop(entry);
        drop(cap_guard);

        let parent_arc = { self.sessions.lock().await.get(&root_parent_sid).cloned() };
        if let Some(p_arc) = parent_arc {
            let mut p_entry = p_arc.lock().await;
            if !p_entry.child_sessions.contains(&child_sid) {
                p_entry.child_sessions.push(child_sid.clone());
            }
        }
        Ok(child_sid)
    }

    /// Ensures the given SessionEntry has a live HOT page, waking Frozen or rehydrating Cold state.
    /// Returns `(rehydrated: bool)`.
    pub async fn ensure_session_hot(
        &self,
        entry: &mut SessionEntry,
        desired_engine: Option<EngineKind>,
        override_profile: Option<&str>,
        override_viewport: Option<&ViewportConfig>,
        skip_saved_url_navigation: bool,
    ) -> Result<bool, CodedAppError> {
        entry.last_used = Instant::now();
        if let Some(req_engine) = desired_engine {
            if entry.engine_kind != req_engine {
                if let Some(live) = entry.live.take() {
                    live._event_task.abort();
                    let _ = live.context.dispose().await;
                    self.route_pages.write().await.remove(&entry.session_id);
                    self.route_contexts.write().await.remove(&entry.session_id);
                    entry.state = TabLifecycleState::Cold;
                }
                entry.engine_kind = req_engine;
            }
        }
        if let Some(vp) = override_viewport {
            entry.viewport = vp.clone();
        }
        if let Some(prof) = override_profile {
            entry.auth_profile = Some(prof.to_string());
        }

        if let Some(ref live) = entry.live {
            if live.engine_epoch != self.engine_epoch_for(entry.engine_kind) {
                if let Some(stale) = entry.live.take() {
                    stale._event_task.abort();
                }
                self.route_pages.write().await.remove(&entry.session_id);
                self.route_contexts.write().await.remove(&entry.session_id);
                entry.state = TabLifecycleState::Cold;
                entry.sync_meta();
            }
        }

        if let Some(ref live) = entry.live {
            if entry.state == TabLifecycleState::Frozen {
                let _ = live.page.set_lifecycle_state(LifecycleState::Active).await;
                entry.state = TabLifecycleState::Hot;
            }
            if let Some(vp) = override_viewport {
                let _ = live.page.set_viewport(vp.clone()).await;
            }
            if let Some(prof_name) = override_profile {
                let prof = load_profile(&self.paths.profiles_dir, prof_name)
                    .map_err(CodedAppError::from_engine)?;
                inject_profile_into_context(live.context.as_ref(), &prof).await?;
            }
            entry.sync_meta();
            return Ok(false);
        }

        // Session is COLD (either newly created or hibernated). Claim capacity & engine.
        let cap_guard = self.capacity_lock.lock().await;
        self.ensure_hot_capacity(&entry.session_id).await?;
        let engine = self.ensure_engine_for(entry.engine_kind).await?;
        let engine_epoch = self.engine_epoch_for(entry.engine_kind);

        let ctx = engine
            .claim_context(ContextOptions {
                viewport: entry.viewport.clone(),
                extra_headers: BTreeMap::new(),
            })
            .await
            .map_err(CodedAppError::from_engine)?;

        let saved_state: Option<HibernatedTabState> = if entry.hibernated_file.exists() {
            std::fs::read(&entry.hibernated_file)
                .ok()
                .and_then(|b| rmp_serde::from_slice(&b).ok())
        } else {
            None
        };

        let is_rehydration = saved_state.is_some();

        if let Some(ref state) = saved_state {
            if !state.cookies.is_empty() {
                let _ = ctx.set_cookies(state.cookies.clone()).await;
            }
            if !state.origin_storage.is_empty() {
                let script = build_hibernation_init_script(&state.origin_storage);
                let _ = ctx.add_init_script(&script).await;
            }
            entry.dirty_live_state_warning = state.dirty_live_state_warning;
        }

        // Apply auth profile override or persisted session auth profile
        let active_profile_name = override_profile
            .map(ToString::to_string)
            .or_else(|| entry.auth_profile.clone());
        if let Some(ref prof_name) = active_profile_name {
            let prof = load_profile(&self.paths.profiles_dir, prof_name)
                .map_err(CodedAppError::from_engine)?;
            inject_profile_into_context(ctx.as_ref(), &prof).await?;
        }

        let ctx_arc: Arc<dyn EngineContext> = Arc::from(ctx);
        let live = Self::spawn_live_handles(
            Arc::clone(&ctx_arc),
            entry.telemetry.clone(),
            engine_epoch,
        )
        .await?;
        self.route_pages
            .write()
            .await
            .insert(entry.session_id.clone(), Arc::clone(&live.page));
        self.route_contexts
            .write()
            .await
            .insert(entry.session_id.clone(), ctx_arc);
        if entry.allow_popups {
            let _ = live.page.set_allow_popups(true).await;
        }
        entry.state = TabLifecycleState::Hot;
        entry.live = Some(live);
        entry.sync_meta();
        let _ = std::fs::remove_file(&entry.hibernated_file);
        drop(cap_guard);

        if !skip_saved_url_navigation {
            if let Some(ref state) = saved_state {
                if !state.url.is_empty() && state.url != "about:blank" {
                    let live_ref = entry.live.as_ref().unwrap();
                    let nav = live_ref
                        .page
                        .navigate(&state.url, self.config.settle.default_timeout_ms)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                    let _ = wait_for_smart_settle(
                        live_ref.page.as_ref(),
                        &self.config.settle.ignore_url_patterns,
                        self.config.settle.quiet_window_ms,
                        self.config.settle.default_timeout_ms,
                        false,
                    )
                    .await;
                    if state.scroll_state.window_x != 0.0
                        || state.scroll_state.window_y != 0.0
                        || !state.form_drafts.is_empty()
                    {
                        let restore_js = build_hibernation_restore_dom_js(
                            state.scroll_state.window_x,
                            state.scroll_state.window_y,
                            &state.form_drafts,
                        );
                        let _ = live_ref.page.eval_json(&restore_js, false).await;
                    }
                    entry.url = nav.final_url;
                    entry.title = nav.title;
                    entry.sync_meta();
                }
            }
        }

        Ok(is_rehydration)
    }

    pub async fn refresh_refs_for_entry(
        &self,
        entry: &mut SessionEntry,
        full_page: bool,
    ) -> Result<Vec<ElementRefSummary>, CodedAppError> {
        let Some(ref live) = entry.live else {
            return Ok(Vec::new());
        };
        let raw = live
            .page
            .extract_interactive(full_page, self.config.vision.max_som_badges)
            .await
            .map_err(CodedAppError::from_engine)?;

        entry.ref_map.clear();
        let mut summaries = Vec::with_capacity(raw.len());
        for (idx, item) in raw.iter().enumerate() {
            let ref_id = (idx + 1) as u32;
            entry.ref_map.insert(
                ref_id,
                RefTarget {
                    ref_id,
                    backend_node_id: item.backend_node_id,
                    role: item.role.clone(),
                    name: item.name.clone(),
                    fallback_css: item.fallback_css.clone(),
                    last_center: (item.x + item.width * 0.5, item.y + item.height * 0.5),
                },
            );
            summaries.push(ElementRefSummary {
                ref_id,
                role: item.role.clone(),
                name: item.name.clone(),
                value: item.value.clone(),
                placeholder: item.placeholder.clone(),
                disabled: item.disabled,
                checked: item.checked,
                x: item.x,
                y: item.y,
                width: item.width,
                height: item.height,
            });
        }
        entry.last_elements = raw;
        Ok(summaries)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn build_capsule(
        &self,
        entry: &mut SessionEntry,
        capture_frame: bool,
        full_page: bool,
        raw_only: bool,
        out_path: Option<&str>,
        rehydrated: bool,
        settled: bool,
        settle_warning: Option<String>,
        elapsed_ms: u64,
        batch_steps_completed: Option<usize>,
    ) -> Result<ContextCapsule, CodedAppError> {
        let Some(ref live) = entry.live else {
            return Err(CodedAppError::simple(
                ErrorCode::SessionNotFound,
                "session has no live page",
                true,
            ));
        };

        if let Ok(url) = live.page.current_url().await {
            entry.url = url;
        }
        if let Ok(title) = live.page.current_title().await {
            entry.title = title;
        }
        if let Ok(Some((framework, message))) = live.page.extract_framework_overlay().await {
            entry
                .telemetry
                .lock()
                .await
                .push(TelemetryEventKind::FrameworkErrorOverlay { framework, message });
        }

        let refs = self.refresh_refs_for_entry(entry, full_page).await?;

        if capture_frame {
            let live = entry.live.as_ref().unwrap();
            let raw_frame = live
                .page
                .capture_frame(CaptureOptions { full_page })
                .await
                .map_err(CodedAppError::from_engine)?;
            let annotated = playright_vision::annotate_and_encode_webp_frame(
                &raw_frame,
                &entry.last_elements,
                !raw_only,
            )
            .map_err(|e| CodedAppError::simple(ErrorCode::EngineUnavailable, e.to_string(), false))?;

            entry.frame_counter += 1;
            let dest = if let Some(custom) = out_path {
                PathBuf::from(custom)
            } else {
                let dir = self.paths.frames_dir.join(&entry.session_id);
                let _ = std::fs::create_dir_all(&dir);
                dir.join(format!("{:04}.webp", entry.frame_counter))
            };
            if let Some(parent) = dest.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(&dest, &annotated.webp_bytes).map_err(|e| {
                CodedAppError::simple(
                    ErrorCode::InvalidRequest,
                    format!("failed to write screenshot {}: {e}", dest.display()),
                    false,
                )
            })?;

            entry.last_frame_path = Some(dest.to_string_lossy().to_string());
            entry.last_frame_w = Some(annotated.width);
            entry.last_frame_h = Some(annotated.height);
            entry.last_frame_bytes = Some(annotated.webp_bytes.len() as u64);
        }

        entry.sync_meta();
        Ok(ContextCapsule {
            session_id: entry.session_id.clone(),
            engine: entry.engine_kind,
            state: entry.state,
            elapsed_ms,
            rehydrated,
            dirty_live_state_warning: entry.dirty_live_state_warning,
            settled,
            settle_warning,
            url: entry.url.clone(),
            title: entry.title.clone(),
            frame_path: entry.last_frame_path.clone(),
            frame_width: entry.last_frame_w,
            frame_height: entry.last_frame_h,
            frame_bytes: entry.last_frame_bytes,
            viewport_width: Some(entry.viewport.width),
            viewport_height: Some(entry.viewport.height),
            refs,
            batch_steps_completed,
        })
    }

    pub async fn resolve_action_target(
        &self,
        entry: &mut SessionEntry,
        target: &str,
        force: bool,
        timeout_ms: u64,
    ) -> Result<(f64, f64, Option<i64>, Option<String>), CodedAppError> {
        let parsed = parse_target_descriptor(entry, target).map_err(|e| *e)?;

        let (ap_res, near_matches) = {
            let Some(ref live) = entry.live else {
                return Err(CodedAppError::simple(
                    ErrorCode::SessionNotFound,
                    "session is not live",
                    true,
                ));
            };
            let role_pair = parsed
                .role_name
                .as_ref()
                .map(|(r, n)| (r.as_str(), n.as_str()));
            let res = live
                .page
                .check_actionability(
                    parsed.backend_node_id,
                    parsed.fallback_css.as_deref(),
                    role_pair,
                    parsed.text_query.as_deref(),
                    force,
                    timeout_ms,
                )
                .await
                .map_err(CodedAppError::from_engine)?;
            (res, compute_near_matches(&entry.last_elements, target))
        };

        match ap_res {
            ActionPointResult::Ready {
                x,
                y,
                backend_node_id,
            } => Ok((x, y, backend_node_id.or(parsed.backend_node_id), parsed.fallback_css)),
            ActionPointResult::NotFound => {
                let code = if target.starts_with('@') {
                    ErrorCode::StaleRef
                } else {
                    ErrorCode::ElementNotFound
                };
                Err(CodedAppError::with_details(
                    code,
                    format!("target '{target}' not found on page"),
                    true,
                    CodedAppErrorDetails {
                        near_matches: if near_matches.is_empty() {
                            None
                        } else {
                            Some(near_matches)
                        },
                        snapshot_path: entry.last_frame_path.clone(),
                        ..Default::default()
                    },
                ))
            }
            ActionPointResult::NotVisible => Err(CodedAppError::simple(
                ErrorCode::ElementNotVisible,
                format!("target '{target}' is not visible"),
                true,
            )),
            ActionPointResult::Disabled => Err(CodedAppError::simple(
                ErrorCode::ElementDisabled,
                format!("target '{target}' is disabled"),
                false,
            )),
            ActionPointResult::NotStable => Err(CodedAppError::simple(
                ErrorCode::ElementNotStable,
                format!("target '{target}' did not stabilize across 2 animation frames"),
                true,
            )),
            ActionPointResult::Obscured { blocker } => Err(CodedAppError::simple(
                ErrorCode::ElementObscured,
                format!("target '{target}' is obscured by {blocker}"),
                false,
            )),
        }
    }

    pub async fn run_wait_step(
        &self,
        entry: &mut SessionEntry,
        text: Option<&str>,
        url_glob: Option<&str>,
        selector: Option<&str>,
        ms: Option<u64>,
        timeout_ms: u64,
    ) -> Result<(), CodedAppError> {
        if let Some(delay) = ms {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        if text.is_none() && url_glob.is_none() && selector.is_none() {
            return Ok(());
        }

        let glob_matcher = url_glob
            .map(|pat| Glob::new(pat).map(|g| g.compile_matcher()))
            .transpose()
            .map_err(|e| CodedAppError::simple(ErrorCode::InvalidRequest, format!("invalid --url glob: {e}"), false))?;

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let live = entry.live.as_ref().ok_or_else(|| {
                CodedAppError::simple(ErrorCode::SessionNotFound, "session not live", true)
            })?;

            let mut satisfied = true;

            if let Some(ref matcher) = glob_matcher {
                let current = live
                    .page
                    .current_url()
                    .await
                    .map_err(CodedAppError::from_engine)?;
                if !matcher.is_match(&current) {
                    satisfied = false;
                }
            }

            if satisfied {
                if let Some(needle) = text {
                    let needle_json = serde_json::to_string(needle).unwrap();
                    let found = live
                        .page
                        .eval_json(
                            &format!(
                                "document.body ? (document.body.innerText || '').includes({needle_json}) : false"
                            ),
                            false,
                        )
                        .await
                        .ok()
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if !found {
                        satisfied = false;
                    }
                }
            }

            if satisfied {
                if let Some(sel) = selector {
                    let res = self
                        .resolve_action_target(entry, sel, false, 150)
                        .await;
                    if res.is_err() {
                        satisfied = false;
                    }
                }
            }

            if satisfied {
                return Ok(());
            }

            if Instant::now() >= deadline {
                return Err(CodedAppError::simple(
                    ErrorCode::NavigationTimeout,
                    format!("wait condition timed out after {timeout_ms}ms"),
                    true,
                ));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    pub async fn compute_ts_locator(
        &self,
        entry: &SessionEntry,
        bnid: Option<i64>,
        css: Option<&str>,
        raw_target: &str,
    ) -> String {
        if let Some(ref live) = entry.live {
            if let Ok(Some(expr)) = live.page.extract_resilient_ts_locator(bnid, css).await {
                return expr;
            }
        }
        if let Some(txt) = raw_target.strip_prefix("text=") {
            return format!(
                "page.getByText({})",
                serde_json::to_string(txt).unwrap_or_default()
            );
        }
        format!(
            "page.locator({})",
            serde_json::to_string(css.unwrap_or(raw_target)).unwrap_or_default()
        )
    }

    pub async fn execute_batch_step(
        &self,
        entry: &mut SessionEntry,
        step: &BatchStep,
        default_timeout: u64,
        strict_settle: bool,
    ) -> Result<(bool, Option<String>), CodedAppError> {
        let url_before = entry.url.clone();
        match step {
            BatchStep::Open(opts) => {
                if let Some(ref prof_name) = opts.as_profile {
                    let prof = load_profile(&self.paths.profiles_dir, prof_name)
                        .map_err(CodedAppError::from_engine)?;
                    if let Some(ref live) = entry.live {
                        inject_profile_into_context(live.context.as_ref(), &prof).await?;
                    }
                    entry.auth_profile = Some(prof_name.clone());
                }
                let timeout = opts.timeout_ms.unwrap_or(default_timeout);
                let (outcome, settle) = {
                    let live = entry.live.as_ref().unwrap();
                    let outcome = live
                        .page
                        .navigate(&opts.url, timeout)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                    let settle = wait_for_smart_settle(
                        live.page.as_ref(),
                        &self.config.settle.ignore_url_patterns,
                        self.config.settle.quiet_window_ms,
                        timeout,
                        strict_settle || opts.strict_settle,
                    )
                    .await
                    .map_err(CodedAppError::from_engine)?;
                    (outcome, settle)
                };
                entry.url = outcome.final_url.clone();
                entry.title = outcome.title;
                entry.record_action(
                    RecordedActionKind::Goto {
                        url: opts.url.clone(),
                    },
                    url_before,
                    outcome.final_url,
                );
                self.refresh_refs_for_entry(entry, false).await?;
                Ok((settle.settled, settle.warning))
            }
            BatchStep::Click(opts) => {
                if opts.target.starts_with('@') && entry.ref_map.is_empty() {
                    self.refresh_refs_for_entry(entry, false).await?;
                }
                let timeout = opts.timeout_ms.unwrap_or(default_timeout);
                let (x, y, bnid, css) = self
                    .resolve_action_target(entry, &opts.target, opts.force, timeout)
                    .await?;
                let loc_ts = self
                    .compute_ts_locator(entry, bnid, css.as_deref(), &opts.target)
                    .await;
                let (settle, url_after) = {
                    let live = entry.live.as_ref().unwrap();
                    live.page
                        .mouse_click(x, y, opts.button, opts.click_count)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                    let settle = wait_for_smart_settle(
                        live.page.as_ref(),
                        &self.config.settle.ignore_url_patterns,
                        self.config.settle.quiet_window_ms,
                        timeout,
                        strict_settle || opts.strict_settle,
                    )
                    .await
                    .map_err(CodedAppError::from_engine)?;
                    let url_after = live
                        .page
                        .current_url()
                        .await
                        .unwrap_or_else(|_| url_before.clone());
                    (settle, url_after)
                };
                entry.url = url_after.clone();
                let kind = if opts.click_count >= 2 {
                    RecordedActionKind::DblClick { locator_ts: loc_ts }
                } else {
                    RecordedActionKind::Click { locator_ts: loc_ts }
                };
                entry.record_action(kind, url_before, url_after);
                Ok((settle.settled, settle.warning))
            }
            BatchStep::Fill(opts) => {
                if opts.target.starts_with('@') && entry.ref_map.is_empty() {
                    self.refresh_refs_for_entry(entry, false).await?;
                }
                let timeout = opts.timeout_ms.unwrap_or(default_timeout);
                let (x, y, bnid, css) = self
                    .resolve_action_target(entry, &opts.target, false, timeout)
                    .await?;
                let loc_ts = self
                    .compute_ts_locator(entry, bnid, css.as_deref(), &opts.target)
                    .await;
                let live = entry.live.as_ref().unwrap();
                live.page
                    .fill_target(x, y, bnid, css.as_deref(), &opts.value, opts.clear)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                entry.record_action(
                    RecordedActionKind::Fill {
                        locator_ts: loc_ts,
                        value: opts.value.clone(),
                    },
                    url_before.clone(),
                    url_before,
                );
                Ok((true, None))
            }
            BatchStep::Type(opts) => {
                if opts.target.starts_with('@') && entry.ref_map.is_empty() {
                    self.refresh_refs_for_entry(entry, false).await?;
                }
                let timeout = opts.timeout_ms.unwrap_or(default_timeout);
                let (x, y, bnid, css) = self
                    .resolve_action_target(entry, &opts.target, false, timeout)
                    .await?;
                let loc_ts = self
                    .compute_ts_locator(entry, bnid, css.as_deref(), &opts.target)
                    .await;
                let live = entry.live.as_ref().unwrap();
                live.page
                    .mouse_click(x, y, MouseButton::Left, 1)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                live.page
                    .type_text(&opts.text, opts.delay_ms)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                entry.record_action(
                    RecordedActionKind::Type {
                        locator_ts: loc_ts,
                        text: opts.text.clone(),
                    },
                    url_before.clone(),
                    url_before,
                );
                Ok((true, None))
            }
            BatchStep::Press(opts) => {
                let mut loc_ts = None;
                if let Some(ref t) = opts.target {
                    let (x, y, bnid, css) = self
                        .resolve_action_target(entry, t, false, default_timeout)
                        .await?;
                    loc_ts = Some(self.compute_ts_locator(entry, bnid, css.as_deref(), t).await);
                    let live = entry.live.as_ref().unwrap();
                    live.page
                        .mouse_click(x, y, MouseButton::Left, 1)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                }
                let (settle, url_after) = {
                    let live = entry.live.as_ref().unwrap();
                    live.page
                        .key_press(&opts.key)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                    let settle = wait_for_smart_settle(
                        live.page.as_ref(),
                        &self.config.settle.ignore_url_patterns,
                        self.config.settle.quiet_window_ms,
                        opts.timeout_ms.unwrap_or(default_timeout),
                        strict_settle || opts.strict_settle,
                    )
                    .await
                    .map_err(CodedAppError::from_engine)?;
                    let url_after = live
                        .page
                        .current_url()
                        .await
                        .unwrap_or_else(|_| url_before.clone());
                    (settle, url_after)
                };
                entry.url = url_after.clone();
                entry.record_action(
                    RecordedActionKind::Press {
                        locator_ts: loc_ts,
                        key: opts.key.clone(),
                    },
                    url_before,
                    url_after,
                );
                Ok((settle.settled, settle.warning))
            }
            BatchStep::Select(opts) => {
                if opts.target.starts_with('@') && entry.ref_map.is_empty() {
                    self.refresh_refs_for_entry(entry, false).await?;
                }
                let timeout = opts.timeout_ms.unwrap_or(default_timeout);
                let (_, _, bnid, css) = self
                    .resolve_action_target(entry, &opts.target, false, timeout)
                    .await?;
                let loc_ts = self
                    .compute_ts_locator(entry, bnid, css.as_deref(), &opts.target)
                    .await;
                let live = entry.live.as_ref().unwrap();
                live.page
                    .select_options(bnid, css.as_deref(), &[], std::slice::from_ref(&opts.value))
                    .await
                    .map_err(CodedAppError::from_engine)?;
                entry.record_action(
                    RecordedActionKind::Select {
                        locator_ts: loc_ts,
                        value: opts.value.clone(),
                    },
                    url_before.clone(),
                    url_before,
                );
                Ok((true, None))
            }
            BatchStep::Check(opts) => {
                if opts.target.starts_with('@') && entry.ref_map.is_empty() {
                    self.refresh_refs_for_entry(entry, false).await?;
                }
                let timeout = opts.timeout_ms.unwrap_or(default_timeout);
                let (x, y, bnid, css) = self
                    .resolve_action_target(entry, &opts.target, false, timeout)
                    .await?;
                let loc_ts = self
                    .compute_ts_locator(entry, bnid, css.as_deref(), &opts.target)
                    .await;
                let live = entry.live.as_ref().unwrap();
                live.page
                    .set_checked(x, y, bnid, css.as_deref(), opts.checked)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                entry.record_action(
                    RecordedActionKind::Check {
                        locator_ts: loc_ts,
                        checked: opts.checked,
                    },
                    url_before.clone(),
                    url_before,
                );
                Ok((true, None))
            }
            BatchStep::Hover(opts) => {
                if opts.target.starts_with('@') && entry.ref_map.is_empty() {
                    self.refresh_refs_for_entry(entry, false).await?;
                }
                let timeout = opts.timeout_ms.unwrap_or(default_timeout);
                let (x, y, _, _) = self
                    .resolve_action_target(entry, &opts.target, false, timeout)
                    .await?;
                let live = entry.live.as_ref().unwrap();
                live.page
                    .mouse_move(x, y)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok((true, None))
            }
            BatchStep::Scroll(opts) => {
                if let Some(ref target) = opts.to_target {
                    let (_, _, _, _) = self
                        .resolve_action_target(entry, target, true, default_timeout)
                        .await?;
                } else {
                    let (dx, dy) = match opts.direction {
                        ScrollDirection::Down => (0, opts.pixels),
                        ScrollDirection::Up => (0, -opts.pixels),
                        ScrollDirection::Right => (opts.pixels, 0),
                        ScrollDirection::Left => (-opts.pixels, 0),
                    };
                    let live = entry.live.as_ref().unwrap();
                    let _ = live
                        .page
                        .eval_json(&format!("window.scrollBy({dx}, {dy})"), false)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                }
                Ok((true, None))
            }
            BatchStep::Wait(opts) => {
                let timeout = opts.timeout_ms.unwrap_or(default_timeout);
                self.run_wait_step(
                    entry,
                    opts.text.as_deref(),
                    opts.url.as_deref(),
                    opts.selector.as_deref(),
                    opts.ms,
                    timeout,
                )
                .await?;
                if let Some(ref txt) = opts.text {
                    entry.record_action(
                        RecordedActionKind::WaitText { text: txt.clone() },
                        url_before.clone(),
                        url_before,
                    );
                } else if let Some(ref u) = opts.url {
                    entry.record_action(
                        RecordedActionKind::WaitUrl {
                            url_glob: u.clone(),
                        },
                        url_before.clone(),
                        url_before,
                    );
                }
                Ok((true, None))
            }
            BatchStep::AuthUse { name } => {
                let prof = load_profile(&self.paths.profiles_dir, name)
                    .map_err(CodedAppError::from_engine)?;
                let live = entry.live.as_ref().unwrap();
                inject_profile_into_context(live.context.as_ref(), &prof).await?;
                entry.auth_profile = Some(name.clone());
                Ok((true, None))
            }
            BatchStep::Eval(opts) => {
                let live = entry.live.as_ref().unwrap();
                let _ = live
                    .page
                    .eval_json(&opts.expression, true)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok((true, None))
            }
        }
    }

    pub async fn save_auth_profile(
        &self,
        entry: &mut SessionEntry,
        name: &str,
    ) -> Result<playright_protocol::AuthProfileSummary, CodedAppError> {
        let Some(ref live) = entry.live else {
            return Err(CodedAppError::simple(
                ErrorCode::SessionNotFound,
                "cannot capture auth profile from a cold session without page state; open a page first",
                false,
            ));
        };
        let cookies = live
            .context
            .get_cookies()
            .await
            .map_err(CodedAppError::from_engine)?;
        let (origin_storage, _, _, _) = live
            .page
            .capture_page_state()
            .await
            .map_err(CodedAppError::from_engine)?;
        let summary = save_profile(
            &self.paths.profiles_dir,
            name,
            entry.url.clone(),
            cookies,
            origin_storage,
        )
        .map_err(CodedAppError::from_engine)?;
        Ok(summary)
    }

    pub async fn daemon_status(&self) -> DaemonStatus {
        let chrom_opt = { self.chromium_engine.read().await.clone() };
        let chrom_health = if let Some(eng) = chrom_opt {
            eng.health_check().await.ok()
        } else {
            None
        };

        let wk_opt = { self.webkit_engine.read().await.clone() };
        let wk_health = if let Some(eng) = wk_opt {
            eng.health_check().await.ok()
        } else {
            None
        };

        let mut hot_tabs = 0;
        let mut frozen_tabs = 0;
        let mut cold_tabs = 0;
        {
            let fast_map = self.fast_sessions.read().await;
            for fast in fast_map.values() {
                if let Ok(m) = fast.meta.read() {
                    match m.state {
                        TabLifecycleState::Hot => hot_tabs += 1,
                        TabLifecycleState::Frozen => frozen_tabs += 1,
                        TabLifecycleState::Cold => cold_tabs += 1,
                        TabLifecycleState::Prewarmed => {}
                    }
                }
            }
        }

        let pid = std::process::id();
        let daemon_rss = tokio::task::spawn_blocking(move || single_process_rss_bytes(pid))
            .await
            .unwrap_or(0);
        let chromium_pid = chrom_health.as_ref().and_then(|h| h.pid);
        let chromium_rss = chrom_health.as_ref().map(|h| h.tree_rss_bytes).unwrap_or(0);
        let webkit_pid = wk_health.as_ref().and_then(|h| h.pid);
        let webkit_rss = wk_health.as_ref().map(|h| h.tree_rss_bytes).unwrap_or(0);
        let prewarmed = chrom_health.as_ref().map(|h| h.prewarmed_count).unwrap_or(0);

        DaemonStatus {
            daemon_pid: std::process::id(),
            uptime_secs: self.start_time.elapsed().as_secs(),
            daemon_rss_bytes: daemon_rss,
            chromium_pid,
            chromium_tree_rss_bytes: chromium_rss,
            webkit_pid,
            webkit_tree_rss_bytes: webkit_rss,
            total_rss_bytes: daemon_rss + chromium_rss + webkit_rss,
            hot_tabs,
            frozen_tabs,
            cold_tabs,
            prewarmed_contexts: prewarmed,
            max_hot_tabs: self.effective_max_hot_tabs(),
            headed: !self.config.engines.chromium.headless,
            daemon_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    pub async fn list_sessions(&self) -> Vec<SessionSummary> {
        let fast_map = self.fast_sessions.read().await;
        let mut out = Vec::with_capacity(fast_map.len());
        for fast in fast_map.values() {
            if let Ok(m) = fast.meta.read() {
                out.push(SessionSummary {
                    session_id: m.session_id.clone(),
                    engine: m.engine,
                    state: m.state,
                    pinned: m.pinned,
                    url: m.url.clone(),
                    title: m.title.clone(),
                    idle_secs: m.last_used.elapsed().as_secs(),
                    auth_profile: m.auth_profile.clone(),
                    last_frame_path: m.last_frame_path.clone(),
                });
            }
        }
        out.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        out
    }

    pub fn close_session<'a>(
        &'a self,
        target_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            let children: Vec<String> = {
                let opt = { self.sessions.lock().await.get(target_id).cloned() };
                if let Some(arc) = opt {
                    let mut entry = arc.lock().await;
                    std::mem::take(&mut entry.child_sessions)
                } else {
                    Vec::new()
                }
            };
            for child_sid in children {
                let _ = self.close_session(&child_sid).await;
            }

            self.route_pages.write().await.remove(target_id);
            self.route_contexts.write().await.remove(target_id);
            self.fast_sessions.write().await.remove(target_id);
            let removed = self.sessions.lock().await.remove(target_id);
            if let Some(arc) = removed {
                let mut entry = arc.lock().await;
                let parent_opt = entry.parent_session_id.take();
                if let Some(live) = entry.live.take() {
                    live._event_task.abort();
                    let _ = live.context.dispose().await;
                }
                let _ = std::fs::remove_file(&entry.hibernated_file);
                let _ = std::fs::remove_dir_all(self.paths.frames_dir.join(target_id));
                drop(entry);
                if let Some(parent_sid) = parent_opt {
                    let p_opt = { self.sessions.lock().await.get(&parent_sid).cloned() };
                    if let Some(p_arc) = p_opt {
                        let mut p_entry = p_arc.lock().await;
                        p_entry.child_sessions.retain(|c| c != target_id);
                    }
                }
                true
            } else {
                false
            }
        })
    }

    pub async fn close_all_sessions(&self) -> usize {
        self.route_pages.write().await.clear();
        self.route_contexts.write().await.clear();
        self.fast_sessions.write().await.clear();
        let drained: Vec<Arc<Mutex<SessionEntry>>> = {
            let mut map = self.sessions.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        let count = drained.len();
        for arc in drained {
            let mut entry = arc.lock().await;
            if let Some(live) = entry.live.take() {
                live._event_task.abort();
                let _ = live.context.dispose().await;
            }
            let _ = std::fs::remove_file(&entry.hibernated_file);
            let _ = std::fs::remove_dir_all(self.paths.frames_dir.join(&entry.session_id));
        }
        count
    }

    pub async fn navigate_history(
        &self,
        entry: &mut SessionEntry,
        direction: HistoryDirection,
        timeout_ms: u64,
        strict_settle: bool,
    ) -> Result<(bool, Option<String>), CodedAppError> {
        let live = entry.live.as_ref().unwrap();
        match direction {
            HistoryDirection::Back => live
                .page
                .go_back(timeout_ms)
                .await
                .map_err(CodedAppError::from_engine)?,
            HistoryDirection::Forward => live
                .page
                .go_forward(timeout_ms)
                .await
                .map_err(CodedAppError::from_engine)?,
            HistoryDirection::Reload => live
                .page
                .reload(timeout_ms)
                .await
                .map_err(CodedAppError::from_engine)?,
        }
        let settle = wait_for_smart_settle(
            live.page.as_ref(),
            &self.config.settle.ignore_url_patterns,
            self.config.settle.quiet_window_ms,
            timeout_ms,
            strict_settle,
        )
        .await
        .map_err(CodedAppError::from_engine)?;
        Ok((settle.settled, settle.warning))
    }

    pub async fn run_diff_engines(
        &self,
        session_id: &str,
        opts: DiffEnginesOpts,
    ) -> Result<EngineDiffCapsule, CodedAppError> {
        let started = Instant::now();
        let timeout = opts
            .timeout_ms
            .unwrap_or(self.config.settle.default_timeout_ms);

        let (session_url, session_vp, session_prof, cookies, origins, scroll) = {
            let arc = self.get_or_create_session(session_id).await;
            let entry = arc.lock().await;
            let mut ck = Vec::new();
            let mut orig = Vec::new();
            let mut scr = ScrollSnapshot::default();
            if opts.url.is_none() {
                if let Some(ref live) = entry.live {
                    ck = live.context.get_cookies().await.unwrap_or_default();
                    let (o, s, _, _) = live.page.capture_page_state().await.unwrap_or_else(|_| {
                        (Vec::new(), ScrollSnapshot::default(), Vec::new(), false)
                    });
                    orig = o;
                    scr = s;
                } else if entry.hibernated_file.exists() {
                    if let Ok(bytes) = std::fs::read(&entry.hibernated_file) {
                        if let Ok(st) = rmp_serde::from_slice::<HibernatedTabState>(&bytes) {
                            ck = st.cookies;
                            orig = st.origin_storage;
                            scr = st.scroll_state;
                        }
                    }
                }
            }
            (
                entry.url.clone(),
                entry.viewport.clone(),
                entry.auth_profile.clone(),
                ck,
                orig,
                scr,
            )
        };

        let target_url = opts.url.unwrap_or(session_url);
        if target_url.is_empty() || target_url == "about:blank" {
            return Err(CodedAppError::simple(
                ErrorCode::InvalidRequest,
                "diff-engines requires --url <URL> or a session with an already opened page",
                false,
            ));
        }

        let viewport = opts.viewport.unwrap_or(session_vp);
        let profile_name = opts.as_profile.or(session_prof);
        let profile = match profile_name.as_deref() {
            Some(p) => Some(load_profile(&self.paths.profiles_dir, p).map_err(CodedAppError::from_engine)?),
            None => None,
        };

        let cap_guard = self.capacity_lock.lock().await;
        let _ = self.ensure_hot_capacity(session_id).await;
        let (chrom_eng, wk_eng) = tokio::try_join!(
            self.ensure_engine_for(EngineKind::Chromium),
            self.ensure_engine_for(EngineKind::WebKit)
        )?;
        drop(cap_guard);

        let (chrom_res, wk_res) = tokio::try_join!(
            capture_engine_for_diff(
                chrom_eng,
                &target_url,
                &viewport,
                &cookies,
                &origins,
                profile.as_ref(),
                &scroll,
                timeout,
                &self.config.settle.ignore_url_patterns,
                self.config.settle.quiet_window_ms,
                self.config.vision.max_som_badges,
            ),
            capture_engine_for_diff(
                wk_eng,
                &target_url,
                &viewport,
                &cookies,
                &origins,
                profile.as_ref(),
                &scroll,
                timeout,
                &self.config.settle.ignore_url_patterns,
                self.config.settle.quiet_window_ms,
                self.config.vision.max_som_badges,
            )
        )?;

        let (chrom_webp, chrom_elems, chromium_errors) = chrom_res;
        let (wk_webp, wk_elems, webkit_errors) = wk_res;

        let out_dir = opts
            .out_dir
            .map(PathBuf::from)
            .unwrap_or_else(|| self.paths.frames_dir.join(session_id).join("engine-diff"));
        let _ = std::fs::create_dir_all(&out_dir);

        let chromium_frame_path = out_dir.join("chromium.webp");
        let webkit_frame_path = out_dir.join("webkit.webp");
        let diff_frame_path = out_dir.join("engine-diff.webp");

        std::fs::write(&chromium_frame_path, &chrom_webp).map_err(|e| {
            CodedAppError::simple(
                ErrorCode::InvalidRequest,
                format!("failed to write {}: {e}", chromium_frame_path.display()),
                false,
            )
        })?;
        std::fs::write(&webkit_frame_path, &wk_webp).map_err(|e| {
            CodedAppError::simple(
                ErrorCode::InvalidRequest,
                format!("failed to write {}: {e}", webkit_frame_path.display()),
                false,
            )
        })?;

        let yiq_threshold = opts.threshold.clamp(0.01, 1.0);
        let diff = playright_vision::diff_webp_images_normalized(&chrom_webp, &wk_webp, yiq_threshold)
            .map_err(|e| CodedAppError::simple(ErrorCode::EngineUnavailable, e.to_string(), false))?;
        std::fs::write(&diff_frame_path, &diff.diff_webp_bytes).map_err(|e| {
            CodedAppError::simple(
                ErrorCode::InvalidRequest,
                format!("failed to write {}: {e}", diff_frame_path.display()),
                false,
            )
        })?;

        let layout_shifts = compute_layout_shifts(&chrom_elems, &wk_elems);
        let divergence_pct = diff.diff_ratio * 100.0;
        let within_threshold = divergence_pct <= 2.5 && layout_shifts.is_empty();

        Ok(EngineDiffCapsule {
            session_id: session_id.to_string(),
            url: target_url,
            viewport,
            threshold: opts.threshold,
            within_threshold,
            diff_pixels: diff.diff_pixels,
            total_pixels: diff.total_pixels,
            divergence_pct,
            chromium_frame_path: chromium_frame_path.to_string_lossy().to_string(),
            webkit_frame_path: webkit_frame_path.to_string_lossy().to_string(),
            diff_frame_path: diff_frame_path.to_string_lossy().to_string(),
            layout_shifts,
            chromium_errors,
            webkit_errors,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    pub async fn shutdown(&self) {
        self.route_pages.write().await.clear();
        self.route_contexts.write().await.clear();
        self.fast_sessions.write().await.clear();
        let drained: Vec<Arc<Mutex<SessionEntry>>> = {
            let mut map = self.sessions.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for arc in drained {
            let mut entry = arc.lock().await;
            if entry.pinned && entry.session_id.starts_with("test-") {
                if let Some(live) = entry.live.take() {
                    live._event_task.abort();
                    let _ = live.context.dispose().await;
                }
                let _ = std::fs::remove_file(&entry.hibernated_file);
                let _ = std::fs::remove_dir_all(self.paths.frames_dir.join(&entry.session_id));
            } else if entry.live.is_some() {
                // Persist non-test live tabs to 0600 msgpack checkpoints before shutting down engines.
                self.dehydrate_entry(&mut entry).await;
            }
            // Existing Cold sessions keep their `.msgpack` checkpoint intact on disk.
        }
        if let Some(eng) = self.chromium_engine.write().await.take() {
            let _ = eng.shutdown().await;
        }
        if let Some(eng) = self.webkit_engine.write().await.take() {
            let _ = eng.shutdown().await;
        }
        let _ = std::fs::remove_file(&self.paths.socket_path);
        let _ = std::fs::remove_file(&self.paths.pid_path);
        self.shutdown_notify.notify_waiters();
    }
}

pub async fn sweeper_loop(state: Arc<DaemonState>) {
    let mut interval = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = state.shutdown_notify.notified() => break,
        }

        let _ = state.ensure_hot_capacity("").await;

        let arcs: Vec<Arc<Mutex<SessionEntry>>> =
            { state.sessions.lock().await.values().cloned().collect() };

        if arcs.is_empty() && state.config.daemon.idle_timeout_secs > 0 {
            let idle = state.last_activity.lock().await.elapsed().as_secs();
            if idle >= state.config.daemon.idle_timeout_secs {
                info!("Daemon idle timeout ({idle}s) with 0 sessions; shutting down");
                state.shutdown().await;
                break;
            }
        }

        let freeze_after = state.config.memory.freeze_after_secs;
        let hibernate_after = state.config.memory.hibernate_after_secs;

        for arc in arcs {
            let Ok(mut entry) = arc.try_lock() else {
                continue;
            };
            let idle_secs = entry.last_used.elapsed().as_secs();

            if !entry.pinned
                && hibernate_after > 0
                && idle_secs >= hibernate_after
                && matches!(
                    entry.state,
                    TabLifecycleState::Hot | TabLifecycleState::Frozen
                )
            {
                debug!("Idle timeout hibernating session '{}' to COLD", entry.session_id);
                state.dehydrate_entry(&mut entry).await;
                continue;
            }

            if !entry.pinned
                && freeze_after > 0
                && idle_secs >= freeze_after
                && entry.state == TabLifecycleState::Hot
            {
                if let Some(ref live) = entry.live {
                    let _ = live.page.set_lifecycle_state(LifecycleState::Frozen).await;
                    entry.state = TabLifecycleState::Frozen;
                    entry.sync_meta();
                    debug!("Froze idle session '{}'", entry.session_id);
                }
            }
        }

        prune_frame_cache(&state.paths.frames_dir, state.config.daemon.frame_cache_max_mb);
    }
}

fn collect_files_recursive(dir: &Path, files: &mut Vec<(std::time::SystemTime, u64, PathBuf)>, total: &mut u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            collect_files_recursive(&path, files, total);
        } else if meta.is_file() {
            let len = meta.len();
            *total += len;
            let modified = meta
                .modified()
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            files.push((modified, len, path));
        }
    }
}

fn prune_frame_cache(frames_dir: &Path, max_mb: usize) {
    if max_mb == 0 {
        return;
    }
    let max_bytes = (max_mb as u64) * 1024 * 1024;
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
    let mut total_bytes = 0u64;

    collect_files_recursive(frames_dir, &mut files, &mut total_bytes);

    if total_bytes <= max_bytes {
        return;
    }
    files.sort_by_key(|(m, _, _)| *m);
    for (_, len, path) in files {
        if total_bytes <= max_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total_bytes = total_bytes.saturating_sub(len);
        }
    }
}

fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(bytes)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes)
    }
}

async fn inject_profile_into_context(
    ctx: &dyn EngineContext,
    prof: &AuthProfile,
) -> Result<(), CodedAppError> {
    if !prof.cookies.is_empty() {
        ctx.set_cookies(prof.cookies.clone())
            .await
            .map_err(CodedAppError::from_engine)?;
    }
    if !prof.origin_storage.is_empty() {
        let init_js = build_hibernation_init_script(&prof.origin_storage);
        ctx.add_init_script(&init_js)
            .await
            .map_err(CodedAppError::from_engine)?;
        // Also populate immediately if context is already on matching origin
        if let Ok(page) = ctx.primary_page().await {
            let _ = page.eval_json(&init_js, false).await;
        }
    }
    Ok(())
}

struct ParsedTarget {
    backend_node_id: Option<i64>,
    fallback_css: Option<String>,
    role_name: Option<(String, String)>,
    text_query: Option<String>,
}

fn parse_target_descriptor(entry: &SessionEntry, target: &str) -> Result<ParsedTarget, Box<CodedAppError>> {
    if let Some(stripped) = target.strip_prefix('@') {
        let ref_id = stripped.parse::<u32>().map_err(|_| {
            Box::new(CodedAppError::simple(
                ErrorCode::InvalidRequest,
                format!("invalid ref syntax '{target}', expected @<number>"),
                false,
            ))
        })?;
        let Some(rt) = entry.ref_map.get(&ref_id) else {
            return Err(Box::new(CodedAppError::with_details(
                ErrorCode::StaleRef,
                format!("unknown ref '{target}' (run `playright snap` to refresh refs)"),
                true,
                CodedAppErrorDetails {
                    near_matches: {
                        let m = compute_near_matches(&entry.last_elements, target);
                        if m.is_empty() { None } else { Some(m) }
                    },
                    snapshot_path: entry.last_frame_path.clone(),
                    ..Default::default()
                },
            )));
        };
        let role_name = if !rt.name.is_empty() {
            Some((rt.role.clone(), rt.name.clone()))
        } else {
            None
        };
        return Ok(ParsedTarget {
            backend_node_id: rt.backend_node_id,
            fallback_css: Some(rt.fallback_css.clone()),
            role_name,
            text_query: None,
        });
    }

    if let Some(txt) = target.strip_prefix("text=") {
        return Ok(ParsedTarget {
            backend_node_id: None,
            fallback_css: None,
            role_name: None,
            text_query: Some(txt.to_string()),
        });
    }

    if let Some(role_spec) = target.strip_prefix("role=") {
        if let Some((role, name)) = role_spec.split_once(':') {
            return Ok(ParsedTarget {
                backend_node_id: None,
                fallback_css: None,
                role_name: Some((role.trim().to_string(), name.trim().to_string())),
                text_query: None,
            });
        }
    }

    Ok(ParsedTarget {
        backend_node_id: None,
        fallback_css: Some(target.to_string()),
        role_name: None,
        text_query: None,
    })
}

fn compute_near_matches(elements: &[InteractiveElementRaw], query: &str) -> Vec<ElementRefSummary> {
    let q = query.trim_start_matches('@').to_lowercase();
    let mut scored: Vec<(i32, usize, &InteractiveElementRaw)> = elements
        .iter()
        .enumerate()
        .filter_map(|(i, el)| {
            let name_l = el.name.to_lowercase();
            let role_l = el.role.to_lowercase();
            let mut score = 0i32;
            if !q.is_empty() && (name_l.contains(&q) || role_l.contains(&q)) {
                score += 10;
            } else if !el.name.is_empty() {
                score += 1;
            }
            if score > 0 {
                Some((score, i, el))
            } else {
                None
            }
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored
        .into_iter()
        .take(3)
        .map(|(_, idx, el)| ElementRefSummary {
            ref_id: (idx + 1) as u32,
            role: el.role.clone(),
            name: el.name.clone(),
            value: el.value.clone(),
            placeholder: el.placeholder.clone(),
            disabled: el.disabled,
            checked: el.checked,
            x: el.x,
            y: el.y,
            width: el.width,
            height: el.height,
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn macos_vm_pressure_level() -> i32 {
    use std::ffi::CString;
    let Ok(name) = CString::new("kern.memorystatus_vm_pressure_level") else {
        return 1;
    };
    let mut level: i32 = 1;
    let mut size = std::mem::size_of::<i32>();
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&mut level as *mut i32) as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 {
        level
    } else {
        1
    }
}

#[cfg(not(target_os = "macos"))]
fn macos_vm_pressure_level() -> i32 {
    1
}

#[allow(clippy::too_many_arguments)]
async fn capture_engine_for_diff(
    engine: Arc<dyn BrowserEngine>,
    url: &str,
    viewport: &ViewportConfig,
    cookies: &[CookieRecord],
    origins: &[OriginStorageSnapshot],
    profile: Option<&AuthProfile>,
    scroll: &ScrollSnapshot,
    timeout_ms: u64,
    ignore_patterns: &[String],
    quiet_window_ms: u64,
    max_som_badges: usize,
) -> Result<(Vec<u8>, Vec<InteractiveElementRaw>, Vec<TelemetryEventKind>), CodedAppError> {
    let ctx = engine
        .claim_context(ContextOptions {
            viewport: viewport.clone(),
            extra_headers: BTreeMap::new(),
        })
        .await
        .map_err(CodedAppError::from_engine)?;

    if !cookies.is_empty() {
        let _ = ctx.set_cookies(cookies.to_vec()).await;
    }
    if !origins.is_empty() {
        let script = build_hibernation_init_script(origins);
        let _ = ctx.add_init_script(&script).await;
    }
    if let Some(prof) = profile {
        inject_profile_into_context(ctx.as_ref(), prof).await?;
    }

    let res = async {
        let page = ctx.primary_page().await.map_err(CodedAppError::from_engine)?;
        let mut rx = page.subscribe_events();

        let _ = page
            .navigate(url, timeout_ms)
            .await
            .map_err(CodedAppError::from_engine)?;
        let _ = wait_for_smart_settle(
            page.as_ref(),
            ignore_patterns,
            quiet_window_ms,
            timeout_ms,
            false,
        )
        .await;

        if scroll.window_x != 0.0 || scroll.window_y != 0.0 {
            let _ = page
                .eval_json(
                    &format!("window.scrollTo({}, {})", scroll.window_x, scroll.window_y),
                    false,
                )
                .await;
        }

        let _ = page.eval_json("document.fonts.ready", true).await;
        let _ = page
            .eval_json(
                r#"(() => {
                  if (!document.getElementById('__pr_freeze_anim')) {
                    const s = document.createElement('style');
                    s.id = '__pr_freeze_anim';
                    s.textContent = '*, *::before, *::after { animation-duration: 0s !important; animation-delay: 0s !important; transition-duration: 0s !important; transition-delay: 0s !important; caret-color: transparent !important; }';
                    document.head?.appendChild(s);
                  }
                })()"#,
                false,
            )
            .await;

        let elements = page
            .extract_interactive(false, max_som_badges)
            .await
            .map_err(CodedAppError::from_engine)?;
        let raw_frame = page
            .capture_frame(CaptureOptions { full_page: false })
            .await
            .map_err(CodedAppError::from_engine)?;
        let encoded =
            playright_vision::annotate_and_encode_webp_frame(&raw_frame, &[], false).map_err(|e| {
                CodedAppError::simple(ErrorCode::EngineUnavailable, e.to_string(), false)
            })?;

        let mut errors = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let EngineRawEvent::Telemetry(kind) = ev {
                if matches!(
                    kind,
                    TelemetryEventKind::ConsoleError { .. }
                        | TelemetryEventKind::UncaughtError { .. }
                        | TelemetryEventKind::HttpFailure { .. }
                        | TelemetryEventKind::RequestFailed { .. }
                        | TelemetryEventKind::FrameworkErrorOverlay { .. }
                ) {
                    errors.push(kind);
                }
            }
        }
        Ok((encoded.webp_bytes, elements, errors))
    }
    .await;

    let _ = ctx.dispose().await;
    res
}

fn compute_layout_shifts(
    chromium_elems: &[InteractiveElementRaw],
    webkit_elems: &[InteractiveElementRaw],
) -> Vec<ElementLayoutDrift> {
    let mut shifts = Vec::new();
    let mut used_wk = vec![false; webkit_elems.len()];

    for (idx, ce) in chromium_elems.iter().enumerate() {
        let name_trimmed = ce.name.trim();
        if name_trimmed.is_empty() {
            continue;
        }
        let Some((wk_idx, we)) = webkit_elems.iter().enumerate().find(|(i, we)| {
            !used_wk[*i] && we.role == ce.role && we.name.trim() == name_trimmed
        }) else {
            continue;
        };
        used_wk[wk_idx] = true;
        let dx = we.x - ce.x;
        let dy = we.y - ce.y;
        let dw = we.width - ce.width;
        let dh = we.height - ce.height;
        if dx.abs() > 4.0 || dy.abs() > 4.0 || dw.abs() > 6.0 || dh.abs() > 6.0 {
            shifts.push(ElementLayoutDrift {
                ref_id: (idx + 1) as u32,
                role: ce.role.clone(),
                name: ce.name.clone(),
                dx,
                dy,
                dw,
                dh,
            });
        }
    }
    shifts
}
