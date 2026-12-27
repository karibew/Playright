use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::{Duration, Instant};

use globset::Glob;
use playright_cdp::{
    build_hibernation_init_script, build_hibernation_restore_dom_js,
    discover_chrome_binary_for_mode, resolve_channel_binary, ChromiumEngine, ChromiumLaunchConfig,
    IgnoreDefaultArgs,
};
use playright_engine::process_mem::single_process_rss_bytes;
use playright_engine::{
    ActionPointResult, BrowserEngine, CaptureOptions, ContextOptions, CookieRecord, EngineContext,
    EngineError, EnginePage, EngineRawEvent, HibernatedTabState, InteractiveElementRaw,
    LifecycleState, OriginStorageSnapshot, ScrollSnapshot,
};
use playright_protocol::{
    BatchStep, ContextCapsule, DaemonLaunchInfo, DaemonStatus, DiffEnginesOpts, ElementLayoutDrift,
    ElementRefSummary, EngineDiffCapsule, EngineKind, ErrorCode, HistoryDirection, MouseButton,
    RpcError, ScrollDirection, SessionSummary, TabLifecycleState, TelemetryDelta, TelemetryEvent,
    TelemetryEventKind, ViewportConfig,
};
use playright_webkit::{IosSafariDriver, WebKitEngine};
use tokio::sync::{Mutex, Notify, RwLock};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::auth::{load_profile, now_unix_ms, save_profile, AuthProfile};
use crate::config::{PlayRightConfig, RuntimePaths};
use crate::recorder::{ActionLogEntry, RecordedActionKind};
use crate::settle::wait_for_smart_settle;
use crate::retention::{self, Kind};

const TELEMETRY_RING_CAPACITY: usize = 1024;

#[derive(Debug, Clone)]
pub struct RefTarget {
    pub ref_id: u32,
    pub backend_node_id: Option<i64>,
    pub role: String,
    pub name: String,
    pub fallback_css: String,
    pub last_center: (f64, f64),
}

pub fn is_console_event(kind: &TelemetryEventKind) -> bool {
    matches!(
        kind,
        TelemetryEventKind::ConsoleError { .. }
            | TelemetryEventKind::ConsoleWarn { .. }
            | TelemetryEventKind::ConsoleInfo { .. }
            | TelemetryEventKind::UncaughtError { .. }
            | TelemetryEventKind::FrameworkErrorOverlay { .. }
    )
}

pub fn is_network_event(kind: &TelemetryEventKind) -> bool {
    matches!(
        kind,
        TelemetryEventKind::HttpFailure { .. }
            | TelemetryEventKind::RequestFailed { .. }
            | TelemetryEventKind::HttpRequest { .. }
    )
}

#[derive(Debug)]
pub struct TelemetryBuffer {
    pub events: VecDeque<TelemetryEvent>,
    pub next_seq: u64,
    pub last_delivered_seq: u64,
    pub total_dropped: u64,
    /// Evicted events by stream, so `console` / `network` totals do not count each other's.
    pub dropped_console: u64,
    pub dropped_network: u64,
    pub current_url: Option<String>,
    pub crashed: bool,
    /// Lowercase route pathnames visited during the session (for §7.8 `--impacted` without
    /// requiring an extra SDK network listener socket).
    pub visited_routes: Vec<String>,
    visited_routes_seen: HashSet<String>,
}

impl Default for TelemetryBuffer {
    fn default() -> Self {
        Self::new()
    }
}

fn extract_route_pathname(raw_url: &str) -> Option<String> {
    let rest = raw_url
        .strip_prefix("http://")
        .or_else(|| raw_url.strip_prefix("https://"))?;
    let path_start = rest.find('/')?;
    let after_host = &rest[path_start..];
    let path_end = after_host.find(['?', '#']).unwrap_or(after_host.len());
    let path = &after_host[..path_end];
    if path.is_empty() {
        Some("/".to_string())
    } else {
        Some(path.to_ascii_lowercase())
    }
}

impl TelemetryBuffer {
    pub fn new() -> Self {
        Self {
            events: VecDeque::with_capacity(TELEMETRY_RING_CAPACITY),
            next_seq: 1,
            last_delivered_seq: 0,
            total_dropped: 0,
            dropped_console: 0,
            dropped_network: 0,
            current_url: None,
            crashed: false,
            visited_routes: Vec::new(),
            visited_routes_seen: HashSet::new(),
        }
    }

    pub fn record_visited_route(&mut self, url: &str, priority: bool) {
        if !priority && self.visited_routes.len() >= 64 {
            return;
        }
        if priority && self.visited_routes.len() >= 128 {
            return;
        }
        if let Some(pathname) = extract_route_pathname(url) {
            if self.visited_routes_seen.insert(pathname.clone()) {
                self.visited_routes.push(pathname);
            }
        }
    }

    pub fn push(&mut self, kind: TelemetryEventKind) {
        match &kind {
            TelemetryEventKind::FrameNavigated {
                url,
                parent_frame_id: None,
                ..
            } => self.record_visited_route(url, true),
            TelemetryEventKind::HttpRequest { url, .. }
            | TelemetryEventKind::HttpFailure { url, .. } => {
                self.record_visited_route(url, false);
            }
            _ => {}
        }
        if self.events.len() >= TELEMETRY_RING_CAPACITY {
            if let Some(evicted) = self.events.pop_front() {
                if is_console_event(&evicted.kind) {
                    self.dropped_console += 1;
                } else if is_network_event(&evicted.kind) {
                    self.dropped_network += 1;
                }
            }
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
        self.dropped_console = 0;
        self.dropped_network = 0;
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
        // `dropped_console` / `dropped_network` stay: they count the session's whole history.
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
    pub state_since: Instant,
    pub worker_pid: Option<u32>,
    /// Kernel-authenticated peer PID of the process holding the test lease, if leased.
    pub lease_owner_pid: Option<u32>,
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
    pub flight_recorder: crate::flight_recorder::FlightRecorderHandle,
}

pub struct SessionEntry {
    pub session_id: String,
    pub parent_session_id: Option<String>,
    /// Kernel-authenticated peer PID of the process holding this test lease (and its children).
    pub lease_owner_pid: Option<u32>,
    /// `(color_scheme, locale, timezone_id)` requested by the test that leased this context;
    /// every other page of the context inherits it.
    pub test_emulation: Option<(Option<String>, Option<String>, Option<String>)>,
    pub child_sessions: Vec<String>,
    pub allow_popups: bool,
    pub ignore_https_errors: bool,
    pub is_mobile: bool,
    pub has_touch: bool,
    pub user_agent: Option<String>,
    pub http_credentials: Option<playright_protocol::HttpCredentialsSpec>,
    pub javascript_enabled: bool,
    pub record_video: Option<playright_protocol::RecordVideoSpec>,
    pub video_recorder: Option<crate::video::VideoRecorder>,
    pub engine_kind: EngineKind,
    pub state: TabLifecycleState,
    pub pinned: bool,
    pub last_used: Instant,
    pub auth_profile: Option<String>,
    pub viewport: ViewportConfig,
    pub url: String,
    pub title: String,
    pub ref_map: HashMap<u32, RefTarget>,
    /// Bumped on every ref rebuild.
    pub last_ref_generation: u64,
    /// The ref table the caller last saw, kept when a rebuild replaces it.
    pub prev_ref_map: HashMap<u32, RefTarget>,
    /// URL of the document `prev_ref_map` was captured from; cleared when an explicit `open`
    /// step or an unrequested mid-batch page change moves to another document so a unique
    /// `(role, name)` match from an earlier page cannot authorise `@N` on a new landing page.
    pub prev_ref_url: Option<String>,
    /// URL at which the currently disclosed `ref_map` (`refs_unseen == false`) was handed out.
    pub seen_ref_url: Option<String>,
    /// Why refs were last rebuilt (`open <url>`, `batch step #2 failure snap`, ...).
    pub last_ref_reason: Option<String>,
    /// Reason to record for the next rebuild performed by `build_capsule`.
    pub next_ref_reason: Option<String>,
    /// True while the current ref table was rebuilt without being returned to the caller.
    pub refs_unseen: bool,
    /// The document was rebuilt since the refs were read (hibernation, daemon restart): a ref
    /// then only designates an element that still bears its name.
    pub refs_rebound: bool,
    /// Refs of the current (unseen) table the caller has nevertheless been told about, through
    /// a stale-ref diagnostic or near matches.
    pub disclosed_refs: std::collections::HashSet<u32>,
    /// Set while a batch that navigated explicitly (`open`) is running: its later steps address
    /// the new page on purpose, so the stale-ref guard does not apply to them.
    pub batch_explicit_nav: bool,
    pub last_elements: Vec<InteractiveElementRaw>,
    pub telemetry: Arc<Mutex<TelemetryBuffer>>,
    pub flight_recorder: crate::flight_recorder::FlightRecorderHandle,
    pub meta: Arc<StdRwLock<SessionMetaSnapshot>>,
    pub action_log: Vec<ActionLogEntry>,
    pub frame_counter: u64,
    pub last_frame_path: Option<String>,
    pub last_raw_frame_path: Option<String>,
    pub last_frame_w: Option<u32>,
    pub last_frame_h: Option<u32>,
    pub last_frame_bytes: Option<u64>,
    pub dirty_live_state_warning: bool,
    pub hibernated_file: PathBuf,
    pub live: Option<LiveSessionHandles>,
}

impl SessionEntry {
    /// Whether naming `ref_id` in a diagnostic tells the caller what it now designates. Not
    /// when the caller's own table had that number for a control of the same role and name
    /// on another DOM node: it would read the line as its old ref and act on a neighbour.
    pub fn ref_is_disclosable(&self, ref_id: u32) -> bool {
        match (self.prev_ref_map.get(&ref_id), self.ref_map.get(&ref_id)) {
            (Some(old), Some(new)) if self.refs_unseen && old.role == new.role && old.name == new.name => {
                matches!((old.backend_node_id, new.backend_node_id), (Some(a), Some(b)) if a == b)
            }
            _ => true,
        }
    }

    /// Starts a rebuild of the ref table the caller has not asked for. Only a table the
    /// caller actually received is worth remembering: several unseen rebuilds in a row must
    /// not overwrite the caller's last known view, or a stale `@N` could no longer be told
    /// apart from a valid one.
    pub fn begin_ref_rebuild(&mut self, reason: &str) {
        if !self.ref_map.is_empty() && !self.refs_unseen {
            self.prev_ref_map = std::mem::take(&mut self.ref_map);
            self.prev_ref_url = self.seen_ref_url.clone();
        }
        self.refs_unseen = true;
        self.refs_rebound = false;
        self.disclosed_refs.clear();
        self.last_ref_generation += 1;
        self.last_ref_reason = Some(reason.to_string());
        self.ref_map.clear();
    }

    /// Puts back the `@N` table saved with a hibernated session (daemon restart). As after an
    /// in-memory hibernation, each ref re-binds by (role, name) on the rebuilt page.
    pub fn restore_hibernated_refs(&mut self, refs: Vec<playright_engine::HibernatedRef>) {
        self.refs_rebound = !refs.is_empty();
        for r in refs {
            self.ref_map.insert(
                r.ref_id,
                RefTarget {
                    ref_id: r.ref_id,
                    backend_node_id: None,
                    role: r.role,
                    name: r.name,
                    fallback_css: r.fallback_css,
                    last_center: (0.0, 0.0),
                },
            );
        }
    }


    pub fn new(session_id: String, paths: &RuntimePaths, viewport: ViewportConfig) -> Self {
        let meta = Arc::new(StdRwLock::new(SessionMetaSnapshot {
            state_since: Instant::now(),
            worker_pid: None,
            lease_owner_pid: None,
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
        let flight_recorder =
            crate::flight_recorder::FlightRecorderHandle::new_inactive(&session_id);
        Self {
            hibernated_file: retention::checkpoint(paths, &session_id),
            session_id,
            parent_session_id: None,
            lease_owner_pid: None,
            test_emulation: None,
            child_sessions: Vec::new(),
            allow_popups: false,
            ignore_https_errors: false,
            is_mobile: false,
            has_touch: false,
            user_agent: None,
            http_credentials: None,
            javascript_enabled: true,
            record_video: None,
            video_recorder: None,
            engine_kind: EngineKind::Chromium,
            state: TabLifecycleState::Cold,
            pinned: false,
            last_used: Instant::now(),
            auth_profile: None,
            viewport,
            url: "about:blank".to_string(),
            title: String::new(),
            ref_map: HashMap::new(),
            last_ref_generation: 0,
            prev_ref_map: HashMap::new(),
            prev_ref_url: None,
            seen_ref_url: None,
            last_ref_reason: None,
            next_ref_reason: None,
            refs_unseen: false,
            refs_rebound: false,
            disclosed_refs: std::collections::HashSet::new(),
            batch_explicit_nav: false,
            last_elements: Vec::new(),
            telemetry: Arc::new(Mutex::new(TelemetryBuffer::new())),
            flight_recorder,
            meta,
            action_log: Vec::new(),
            frame_counter: 0,
            last_frame_path: None,
            last_raw_frame_path: None,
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
            flight_recorder: self.flight_recorder.clone(),
        }
    }

    pub fn sync_meta(&self) {
        if let Ok(mut m) = self.meta.write() {
            m.engine = self.engine_kind;
            if m.state != self.state {
                m.state_since = Instant::now();
            }
            m.state = self.state;
            m.pinned = self.pinned;
            m.lease_owner_pid = self.lease_owner_pid;
            m.url = self.url.clone();
            m.title = self.title.clone();
            m.viewport = self.viewport.clone();
            m.last_used = self.last_used;
            m.auth_profile = self.auth_profile.clone();
            m.last_frame_path = self.last_frame_path.clone();
        }
    }

    pub fn record_action(&mut self, kind: RecordedActionKind, url_before: String, url_after: String) {
        if matches!(
            kind,
            RecordedActionKind::Fill { secret: true, .. }
                | RecordedActionKind::Type { secret: true, .. }
                | RecordedActionKind::Select { secret: true, .. }
        ) {
            self.flight_recorder.mark_current_action_secret();
        }
        if !self.session_id.starts_with("test-") {
            self.action_log.push(ActionLogEntry {
                kind,
                url_before,
                url_after,
            });
        }
    }
}

#[derive(Clone, Copy)]
pub enum CaptureOutput<'a> {
    Export(&'a str),
    Failure(&'a str),
}

pub struct DaemonState {
    pub(crate) runs: Mutex<HashMap<u32, crate::top::Run>>,
    pub(crate) worker_budget: Arc<tokio::sync::Semaphore>,
    pub(crate) web_servers: Mutex<crate::web_server::Pool>,
    pub paths: RuntimePaths,
    pub config: PlayRightConfig,
    pub chromium_engine: Arc<RwLock<Option<Arc<ChromiumEngine>>>>,
    pub chromium_profile_dir: Mutex<Option<PathBuf>>,
    pub webkit_engine: Arc<RwLock<Option<Arc<WebKitEngine>>>>,
    pub ios_safari_engine: Arc<RwLock<Option<Arc<IosSafariDriver>>>>,
    pub chromium_epoch: AtomicU64,
    pub webkit_epoch: AtomicU64,
    pub ios_safari_epoch: AtomicU64,
    pub sessions: Arc<RwLock<HashMap<String, Arc<Mutex<SessionEntry>>>>>,
    pub fast_sessions: Arc<RwLock<HashMap<String, SessionFastHandle>>>,
    pub route_pages: Arc<RwLock<HashMap<String, Arc<dyn EnginePage>>>>,
    pub route_contexts: Arc<RwLock<HashMap<String, Arc<dyn EngineContext>>>>,
    pub capacity_lock: Mutex<()>,
    /// Sessions that passed the capacity check and are getting their context, outside
    /// `capacity_lock`: counted as hot by the next checks.
    pub hot_reservations: Arc<AtomicUsize>,
    pub start_time: Instant,
    /// Milliseconds since `start_time` of the most recent daemon activity (lock-free).
    pub last_activity_ms: AtomicU64,
    /// Approximate artifact bytes written since the last active retention sweep (watermark).
    pub retention_dirty_bytes: AtomicU64,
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

/// One session between its capacity check and its context (see `hot_reservations`).
struct HotReservation(Arc<AtomicUsize>);

impl HotReservation {
    fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(count))
    }
}

impl Drop for HotReservation {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl DaemonState {
    pub fn new(paths: RuntimePaths, config: PlayRightConfig) -> Self {
        let mut initial_sessions = HashMap::new();
        let mut initial_fast = HashMap::new();
        if let Ok(entries) = std::fs::read_dir(&paths.hibernated_dir) {
            for item in entries.flatten() {
                let p = item.path();
                let name = if item.file_type().is_ok_and(|t| t.is_dir()) {
                    p.file_name()
                } else if p.extension().is_some_and(|s| s == "msgpack") {
                    p.file_stem()
                } else {
                    continue;
                };
                let Some(sid) = name.and_then(|s| s.to_str()) else {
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
                if let Ok(bytes) = std::fs::read(&entry.hibernated_file) {
                    if let Ok(st) = rmp_serde::from_slice::<HibernatedTabState>(&bytes) {
                        entry.url = st.url;
                        entry.title = st.title;
                        entry.engine_kind = st.engine;
                        entry.viewport = st.viewport;
                        entry.auth_profile = st.auth_profile;
                        entry.last_frame_path = st.last_som_screenshot_path;
                        entry.dirty_live_state_warning = st.dirty_live_state_warning;
                        entry.state = TabLifecycleState::Cold;
                        entry.restore_hibernated_refs(st.refs);
                        entry.sync_meta();
                        initial_fast.insert(sid.to_string(), entry.fast_handle());
                        initial_sessions.insert(sid.to_string(), Arc::new(Mutex::new(entry)));
                    }
                }
            }
        }
        Self {
            runs: Mutex::new(HashMap::new()),
            worker_budget: Arc::new(tokio::sync::Semaphore::new(config.daemon.max_workers)),
            web_servers: Mutex::new(crate::web_server::Pool::new(&config.daemon, paths.runtime_dir.join("web-servers"))),
            paths,
            config,
            chromium_engine: Arc::new(RwLock::new(None)),
            chromium_profile_dir: Mutex::new(None),
            webkit_engine: Arc::new(RwLock::new(None)),
            ios_safari_engine: Arc::new(RwLock::new(None)),
            chromium_epoch: AtomicU64::new(1),
            webkit_epoch: AtomicU64::new(1),
            ios_safari_epoch: AtomicU64::new(1),
            sessions: Arc::new(RwLock::new(initial_sessions)),
            fast_sessions: Arc::new(RwLock::new(initial_fast)),
            route_pages: Arc::new(RwLock::new(HashMap::new())),
            route_contexts: Arc::new(RwLock::new(HashMap::new())),
            capacity_lock: Mutex::new(()),
            hot_reservations: Arc::new(AtomicUsize::new(0)),
            start_time: Instant::now(),
            last_activity_ms: AtomicU64::new(0),
            retention_dirty_bytes: AtomicU64::new(0),
            shutdown_notify: Arc::new(Notify::new()),
        }
    }

    pub fn engine_epoch_for(&self, kind: EngineKind) -> u64 {
        match kind {
            EngineKind::Chromium => self.chromium_epoch.load(Ordering::Acquire),
            EngineKind::WebKit => self.webkit_epoch.load(Ordering::Acquire),
            EngineKind::IosSafari => self.ios_safari_epoch.load(Ordering::Acquire),
        }
    }

    /// Whether the engine process is still there. Runs for every command on a hot
    /// session, so it must stay a cheap in-process check (`browser_pid` / `helper_pid` read
    /// the child's state; `health_check` would also measure its memory through `ps`).
    async fn engine_is_alive(&self, kind: EngineKind) -> bool {
        match kind {
            EngineKind::Chromium => match self.chromium_engine.read().await.as_ref() {
                Some(eng) => eng.browser_pid().is_some(),
                None => false,
            },
            EngineKind::WebKit => match self.webkit_engine.read().await.as_ref() {
                Some(eng) => eng.helper_pid().is_some(),
                None => false,
            },
            EngineKind::IosSafari => match self.ios_safari_engine.read().await.as_ref() {
                Some(eng) => eng.helper_pid().is_some(),
                None => false,
            },
        }
    }

    /// The engine together with the epoch it belongs to, read under the same engine lock:
    /// the epoch only changes while that lock is held for writing, so another worker's
    /// restart can no longer slip between the two reads.
    pub async fn ensure_engine_with_epoch(
        &self,
        kind: EngineKind,
    ) -> Result<(Arc<dyn BrowserEngine>, u64), CodedAppError> {
        match kind {
            EngineKind::Chromium => {
                let (eng, epoch) = self.ensure_chromium_engine_with_epoch().await?;
                Ok((eng as Arc<dyn BrowserEngine>, epoch))
            }
            EngineKind::WebKit => {
                let (eng, epoch) = self.ensure_webkit_engine_with_epoch().await?;
                Ok((eng as Arc<dyn BrowserEngine>, epoch))
            }
            EngineKind::IosSafari => {
                let (eng, epoch) = self.ensure_ios_safari_engine_with_epoch().await?;
                Ok((eng as Arc<dyn BrowserEngine>, epoch))
            }
        }
    }

    pub async fn get_fast_session(&self, session_id: &str) -> Option<SessionFastHandle> {
        self.fast_sessions.read().await.get(session_id).cloned()
    }

    /// Generates a cryptographically random, unguessable `test-<32 hex>` lease session ID.
    pub fn generate_lease_session_id() -> Result<String, CodedAppError> {
        use std::fmt::Write as _;
        use std::io::Read as _;

        let mut bytes = [0u8; 16];
        let mut f = std::fs::File::open("/dev/urandom").map_err(|e| {
            CodedAppError::simple(
                ErrorCode::EngineUnavailable,
                format!("failed to open /dev/urandom for lease session id: {e}"),
                false,
            )
        })?;
        f.read_exact(&mut bytes).map_err(|e| {
            CodedAppError::simple(
                ErrorCode::EngineUnavailable,
                format!("failed to read random bytes for lease session id: {e}"),
                false,
            )
        })?;
        let mut id = String::with_capacity(5 + 32);
        id.push_str("test-");
        for b in bytes {
            let _ = write!(&mut id, "{b:02x}");
        }
        Ok(id)
    }

    /// Allocates an unused cryptographically random lease session ID.
    /// Reads `/dev/urandom` outside the `sessions` lock so concurrent RPCs are never blocked.
    pub async fn allocate_lease_session_id(&self) -> Result<String, CodedAppError> {
        for _ in 0..8 {
            let candidate = Self::generate_lease_session_id()?;
            let sessions = self.sessions.read().await;
            if !sessions.contains_key(&candidate) {
                return Ok(candidate);
            }
        }
        Err(CodedAppError::simple(
            ErrorCode::EngineUnavailable,
            "failed to allocate unique lease session id",
            false,
        ))
    }

    /// Rejects commands targeting a leased test session from any process other than the
    /// lease holder (authenticated via Unix socket peer credentials).
    pub async fn check_lease_access(
        &self,
        session_id: &str,
        peer_pid: Option<u32>,
    ) -> Result<(), CodedAppError> {
        let owner_pid = {
            let fast = self.fast_sessions.read().await;
            fast.get(session_id)
                .and_then(|h| h.meta.read().ok().and_then(|m| m.lease_owner_pid))
        };
        if let Some(owner) = owner_pid {
            if peer_pid != Some(owner) {
                return Err(CodedAppError::simple(
                    ErrorCode::InvalidRequest,
                    format!("session '{session_id}' is leased by another process"),
                    false,
                ));
            }
        }
        Ok(())
    }

    pub fn touch_activity(&self) {
        let ms = self.start_time.elapsed().as_millis() as u64;
        self.last_activity_ms.store(ms, Ordering::Relaxed);
    }

    pub fn idle_secs(&self) -> u64 {
        let now_ms = self.start_time.elapsed().as_millis() as u64;
        let last_ms = self.last_activity_ms.load(Ordering::Relaxed);
        now_ms.saturating_sub(last_ms) / 1000
    }

    pub fn note_retention_bytes(&self, bytes: u64) {
        self.retention_dirty_bytes.fetch_add(bytes, Ordering::Relaxed);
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
            EngineKind::IosSafari => {
                let eng = self.ensure_ios_safari_engine().await?;
                Ok(eng as Arc<dyn BrowserEngine>)
            }
        }
    }

    pub async fn ensure_chromium_engine(&self) -> Result<Arc<ChromiumEngine>, CodedAppError> {
        Ok(self.ensure_chromium_engine_with_epoch().await?.0)
    }

    async fn ensure_chromium_engine_with_epoch(
        &self,
    ) -> Result<(Arc<ChromiumEngine>, u64), CodedAppError> {
        {
            let guard = self.chromium_engine.read().await;
            if let Some(eng) = guard.as_ref() {
                if let Ok(h) = eng.health_check().await {
                    if h.alive {
                        return Ok((Arc::clone(eng), self.engine_epoch_for(EngineKind::Chromium)));
                    }
                }
            }
        }

        let mut guard = self.chromium_engine.write().await;
        if let Some(eng) = guard.as_ref() {
            if let Ok(h) = eng.health_check().await {
                if h.alive {
                    return Ok((Arc::clone(eng), self.engine_epoch_for(EngineKind::Chromium)));
                }
            }
            warn!("Chromium engine is no longer alive; restarting and demoting active Chromium sessions to COLD");
            self.chromium_epoch.fetch_add(1, Ordering::AcqRel);
            self.demote_live_for_engine(EngineKind::Chromium).await;
            let _ = eng.shutdown().await;
            *guard = None;
            self.discard_chromium_profile().await;
        }

        let chrom_cfg = &self.config.engines.chromium;
        let bin = if (chrom_cfg.binary_path.is_empty() || chrom_cfg.binary_path == "auto")
            && chrom_cfg.channel.is_some()
        {
            resolve_channel_binary(
                &self.paths.runtime_dir,
                chrom_cfg.channel.as_deref().unwrap_or_default(),
                chrom_cfg.headless,
            )
            .map_err(CodedAppError::from_engine)?
        } else {
            discover_chrome_binary_for_mode(
                &self.paths.runtime_dir,
                &chrom_cfg.binary_path,
                chrom_cfg.headless,
            )
            .map_err(CodedAppError::from_engine)?
        };

        let profile_dir = retention::browser_dir(&self.paths, Kind::Profiles)
            .map_err(|e| CodedAppError::simple(ErrorCode::EngineUnavailable, e.to_string(), false))?;
        let launch_cfg = ChromiumLaunchConfig {
            binary_path: bin,
            user_data_dir: profile_dir.clone(),
            headless: chrom_cfg.headless,
            renderer_process_limit: chrom_cfg.renderer_process_limit,
            js_max_old_space_mb: chrom_cfg.js_max_old_space_mb,
            gpu_mem_available_mb: chrom_cfg.gpu_mem_available_mb,
            // A visible browser keeps the GPU: someone is watching it.
            gpu: chrom_cfg.gpu || !chrom_cfg.headless,
            extra_args: chrom_cfg.extra_args.clone(),
            ignore_default_args: chrom_cfg.ignore_default_args.clone(),
            devtools: chrom_cfg.devtools,
            env: chrom_cfg.env.clone(),
            proxy_server: chrom_cfg.proxy_server.clone(),
            proxy_bypass: chrom_cfg.proxy_bypass.clone(),
            launch_timeout_ms: chrom_cfg.launch_timeout_ms,
        };

        let eng = match ChromiumEngine::launch(launch_cfg, self.config.memory.prewarmed_contexts).await {
            Ok(e) => e,
            Err(err) => {
                retention::discard(&self.paths, &profile_dir, Kind::Profiles);
                return Err(CodedAppError::from_engine(err));
            }
        };
        *self.chromium_profile_dir.lock().await = Some(profile_dir);
        info!(
            "Chromium engine started (pid={})",
            eng.health_check().await.ok().and_then(|h| h.pid).unwrap_or(0)
        );
        *guard = Some(Arc::clone(&eng));
        Ok((eng, self.engine_epoch_for(EngineKind::Chromium)))
    }

    /// The profile folder of the Chromium that just went away: never keep one per restart.
    async fn discard_chromium_profile(&self) {
        if let Some(old_profile) = self.chromium_profile_dir.lock().await.take() {
            retention::discard(&self.paths, &old_profile, Kind::Profiles);
        }
    }

    pub async fn ensure_webkit_engine(&self) -> Result<Arc<WebKitEngine>, CodedAppError> {
        Ok(self.ensure_webkit_engine_with_epoch().await?.0)
    }

    async fn ensure_webkit_engine_with_epoch(
        &self,
    ) -> Result<(Arc<WebKitEngine>, u64), CodedAppError> {
        {
            let guard = self.webkit_engine.read().await;
            if let Some(eng) = guard.as_ref() {
                if let Ok(h) = eng.health_check().await {
                    if h.alive {
                        return Ok((Arc::clone(eng), self.engine_epoch_for(EngineKind::WebKit)));
                    }
                }
            }
        }

        let mut guard = self.webkit_engine.write().await;
        if let Some(eng) = guard.as_ref() {
            if let Ok(h) = eng.health_check().await {
                if h.alive {
                    return Ok((Arc::clone(eng), self.engine_epoch_for(EngineKind::WebKit)));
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
        Ok((eng, self.engine_epoch_for(EngineKind::WebKit)))
    }

    pub async fn ensure_ios_safari_engine(&self) -> Result<Arc<IosSafariDriver>, CodedAppError> {
        Ok(self.ensure_ios_safari_engine_with_epoch().await?.0)
    }

    async fn ensure_ios_safari_engine_with_epoch(
        &self,
    ) -> Result<(Arc<IosSafariDriver>, u64), CodedAppError> {
        {
            let guard = self.ios_safari_engine.read().await;
            if let Some(eng) = guard.as_ref() {
                if let Ok(h) = eng.health_check().await {
                    if h.alive {
                        return Ok((Arc::clone(eng), self.engine_epoch_for(EngineKind::IosSafari)));
                    }
                }
            }
        }

        let mut guard = self.ios_safari_engine.write().await;
        if let Some(eng) = guard.as_ref() {
            if let Ok(h) = eng.health_check().await {
                if h.alive {
                    return Ok((Arc::clone(eng), self.engine_epoch_for(EngineKind::IosSafari)));
                }
            }
            warn!("iOS Safari engine is no longer alive; restarting and demoting active iOS Safari sessions to COLD");
            self.ios_safari_epoch.fetch_add(1, Ordering::AcqRel);
            self.demote_live_for_engine(EngineKind::IosSafari).await;
            let _ = eng.shutdown().await;
            *guard = None;
        }

        let eng = IosSafariDriver::launch(&self.paths.runtime_dir)
            .await
            .map_err(CodedAppError::from_engine)?;
        info!(
            "iOS Safari engine started (pid={})",
            eng.health_check().await.ok().and_then(|h| h.pid).unwrap_or(0)
        );
        *guard = Some(Arc::clone(&eng));
        Ok((eng, self.engine_epoch_for(EngineKind::IosSafari)))
    }

    pub async fn force_restart_engine(&self, kind: EngineKind, failed_epoch: u64) {
        match kind {
            EngineKind::Chromium => {
                let mut guard = self.chromium_engine.write().await;
                if self.chromium_epoch.load(Ordering::Acquire) != failed_epoch {
                    return;
                }
                if let Some(eng) = guard.take() {
                    warn!("Forcing Chromium engine restart after EngineDisconnected (epoch={failed_epoch})");
                    self.chromium_epoch.fetch_add(1, Ordering::AcqRel);
                    self.demote_live_for_engine(EngineKind::Chromium).await;
                    let _ = eng.shutdown().await;
                    self.discard_chromium_profile().await;
                }
            }
            EngineKind::WebKit => {
                let mut guard = self.webkit_engine.write().await;
                if self.webkit_epoch.load(Ordering::Acquire) != failed_epoch {
                    return;
                }
                if let Some(eng) = guard.take() {
                    warn!("Forcing WebKit engine restart after EngineDisconnected (epoch={failed_epoch})");
                    self.webkit_epoch.fetch_add(1, Ordering::AcqRel);
                    self.demote_live_for_engine(EngineKind::WebKit).await;
                    let _ = eng.shutdown().await;
                }
            }
            EngineKind::IosSafari => {
                let mut guard = self.ios_safari_engine.write().await;
                if self.ios_safari_epoch.load(Ordering::Acquire) != failed_epoch {
                    return;
                }
                if let Some(eng) = guard.take() {
                    warn!("Forcing iOS Safari engine restart after EngineDisconnected (epoch={failed_epoch})");
                    self.ios_safari_epoch.fetch_add(1, Ordering::AcqRel);
                    self.demote_live_for_engine(EngineKind::IosSafari).await;
                    let _ = eng.shutdown().await;
                }
            }
        }
    }

    async fn demote_live_for_engine(&self, kind: EngineKind) {
        let items: Vec<(String, Arc<Mutex<SessionEntry>>)> = {
            self.sessions
                .read()
                .await
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };
        for (sid, arc) in items {
            // Non-blocking try_lock guarantees no deadlock if a caller already holds `entry` lock;
            // callers re-check `live.engine_epoch != self.engine_epoch_for(...)` when re-entering.
            let Ok(mut entry) = arc.try_lock() else {
                if let Some(fast) = self.fast_sessions.read().await.get(&sid) {
                    if fast.meta.read().is_ok_and(|m| m.engine == kind) {
                        fast.flight_recorder.evict_on_hibernation();
                    }
                }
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
                entry.flight_recorder.evict_on_hibernation();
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
        if let Some(existing) = self.sessions.read().await.get(session_id).cloned() {
            return existing;
        }
        let mut entry = SessionEntry::new(
            session_id.to_string(),
            &self.paths,
            self.config.engines.chromium.default_viewport.clone(),
        );
        // Ephemeral `test-*` leases never have a pre-existing hibernated checkpoint on disk.
        if !session_id.starts_with("test-") {
            let hib_path = entry.hibernated_file.clone();
            let loaded = tokio::task::spawn_blocking(move || {
                if !hib_path.exists() {
                    return None;
                }
                std::fs::read(&hib_path)
                    .ok()
                    .and_then(|bytes| rmp_serde::from_slice::<HibernatedTabState>(&bytes).ok())
            })
            .await
            .ok()
            .flatten();
            if let Some(state) = loaded {
                entry.url = state.url;
                entry.title = state.title;
                entry.engine_kind = state.engine;
                entry.viewport = state.viewport;
                entry.auth_profile = state.auth_profile;
                entry.last_frame_path = state.last_som_screenshot_path;
                entry.dirty_live_state_warning = state.dirty_live_state_warning;
                entry.state = TabLifecycleState::Cold;
                // Same as an in-memory hibernation: the refs the caller saw re-bind by
                // (role, name, css), and a ref that now names another control is refused.
                entry.restore_hibernated_refs(state.refs);
            }
        }
        entry.sync_meta();
        let fast = entry.fast_handle();
        let arc = Arc::new(Mutex::new(entry));
        let mut map = self.sessions.write().await;
        if let Some(existing) = map.get(session_id) {
            return Arc::clone(existing);
        }
        map.insert(session_id.to_string(), Arc::clone(&arc));
        drop(map);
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
            let map = self.sessions.read().await;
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
                let map = self.sessions.read().await;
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

            let reserved = self.hot_reservations.load(Ordering::Acquire);
            if (busy_active_count + live_meta.len() + reserved) < cap {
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
            if victim_entry.live.is_some() {
                return Err(CodedAppError::simple(ErrorCode::EngineUnavailable,
                    "could not save the session before eviction", true));
            }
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
            // backendNodeIds belong to the document being torn down; refs survive hibernation
            // by re-binding through (role, name, css) on the rehydrated page.
            for rt in entry.ref_map.values_mut() {
                rt.backend_node_id = None;
            }
            entry.refs_rebound = !entry.ref_map.is_empty();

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
                last_raw_screenshot_path: entry.last_raw_frame_path.clone(),
                last_som_screenshot_path: entry.last_frame_path.clone(),
                dirty_live_state_warning: dirty_warn,
                hibernated_at_unix_ms: now_unix_ms(),
                refs: {
                    // When the table was rebuilt behind the caller's back, what the caller knows
                    // is the previous one: that is the one worth keeping across a restart.
                    let seen = if entry.refs_unseen && !entry.prev_ref_map.is_empty() {
                        &entry.prev_ref_map
                    } else {
                        &entry.ref_map
                    };
                    let mut refs: Vec<playright_engine::HibernatedRef> = seen
                        .values()
                        .map(|rt| playright_engine::HibernatedRef {
                            ref_id: rt.ref_id,
                            role: rt.role.clone(),
                            name: rt.name.clone(),
                            fallback_css: rt.fallback_css.clone(),
                        })
                        .collect();
                    refs.sort_by_key(|r| r.ref_id);
                    refs
                },
            };

            let paths_clone = self.paths.clone();
            let hib_file = entry.hibernated_file.clone();
            let saved = tokio::task::spawn_blocking(move || {
                let bytes = rmp_serde::to_vec_named(&state).map_err(std::io::Error::other)?;
                let len = bytes.len() as u64;
                retention::write(&paths_clone, Kind::Hibernated, &hib_file, &bytes)?;
                Ok::<u64, std::io::Error>(len)
            })
            .await
            .map_err(std::io::Error::other)
            .and_then(|r| r);
            match saved {
                Ok(written) => self.note_retention_bytes(written),
                Err(e) => {
                    warn!("could not persist hibernated session: {e}");
                    entry.live = Some(live);
                    return;
                }
            }

            live._event_task.abort();
            let _ = live.context.dispose().await;
        }
        self.route_pages.write().await.remove(&entry.session_id);
        self.route_contexts.write().await.remove(&entry.session_id);
        entry.state = TabLifecycleState::Cold;
        entry.flight_recorder.evict_on_hibernation();
        entry.sync_meta();
    }

    pub async fn spawn_live_handles(
        ctx: Arc<dyn EngineContext>,
        telemetry: Arc<Mutex<TelemetryBuffer>>,
        flight_recorder: crate::flight_recorder::FlightRecorderHandle,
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
                        flight_recorder.record_telemetry(&kind);
                        tel.lock().await.push(kind);
                    }
                    Ok(EngineRawEvent::FrameNavigated { url }) => {
                        flight_recorder.record_frame_navigated(&url);
                        let mut guard = tel.lock().await;
                        guard.record_visited_route(&url, true);
                        guard.current_url = Some(url);
                    }
                    Ok(EngineRawEvent::TargetCrashed { reason }) => {
                        let crash_ev = TelemetryEventKind::UncaughtError {
                            message: format!("Target crashed: {reason}"),
                            frame_origin: None,
                        };
                        flight_recorder.record_telemetry(&crash_ev);
                        let mut guard = tel.lock().await;
                        guard.crashed = true;
                        guard.push(crash_ev);
                    }
                    // Navigation signals serve input actions' barriers only.
                    Ok(
                        EngineRawEvent::MainFrameNavigationRequested
                        | EngineRawEvent::MainFrameNavigationCommitted { .. }
                        | EngineRawEvent::MainFrameNavigationEnded,
                    ) => {}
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
            let p_arc_opt = { self.sessions.read().await.get(&root_parent_sid).cloned() };
            let Some(p_arc) = p_arc_opt else {
                break;
            };
            let next_parent = { p_arc.lock().await.parent_session_id.clone() };
            match next_parent {
                Some(gp) if gp != root_parent_sid => root_parent_sid = gp,
                _ => break,
            }
        }

        // The popup context was created by the parent's engine: it belongs to the epoch the
        // parent's context was claimed in, whatever the engine has been restarted into since.
        let parent_epoch = {
            let parent = { self.sessions.read().await.get(parent_sid).cloned() };
            match parent {
                Some(arc) => arc.lock().await.live.as_ref().map(|l| l.engine_epoch),
                None => None,
            }
        };

        let (
            inherited_emulation,
            worker_pid,
            lease_owner_pid,
            has_touch,
            is_mobile,
            ignore_https_errors,
            user_agent,
            http_credentials,
            javascript_enabled,
            record_video,
        ) = {
            let root = { self.sessions.read().await.get(&root_parent_sid).cloned() };
            match root {
                Some(arc) => {
                    let root = arc.lock().await;
                    let pid = root.meta.read().ok().and_then(|m| m.worker_pid);
                    (
                        root.test_emulation.clone(),
                        pid,
                        root.lease_owner_pid,
                        root.has_touch,
                        root.is_mobile,
                        root.ignore_https_errors,
                        root.user_agent.clone(),
                        root.http_credentials.clone(),
                        root.javascript_enabled,
                        root.record_video.clone(),
                    )
                }
                None => (None, None, None, false, false, false, None, None, true, None),
            }
        };

        let child_sid = match self.allocate_lease_session_id().await {
            Ok(id) => id,
            Err(e) => {
                let _ = ctx.dispose().await;
                return Err(e);
            }
        };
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

        let engine_epoch = parent_epoch.unwrap_or_else(|| self.engine_epoch_for(engine));
        let mut entry = arc.lock().await;
        entry.parent_session_id = Some(root_parent_sid.clone());
        entry.lease_owner_pid = lease_owner_pid;
        if let Ok(mut meta) = entry.meta.write() {
            meta.worker_pid = worker_pid;
            meta.lease_owner_pid = lease_owner_pid;
        }
        entry.allow_popups = true;
        entry.engine_kind = engine;
        entry.pinned = true;
        entry.viewport = viewport;
        entry.auth_profile = auth_profile;
        entry.has_touch = has_touch;
        entry.is_mobile = is_mobile;
        entry.ignore_https_errors = ignore_https_errors;
        entry.user_agent = user_agent;
        entry.http_credentials = http_credentials;
        entry.javascript_enabled = javascript_enabled;
        entry.record_video = record_video.clone();

        entry.flight_recorder.activate(&child_sid, engine, &entry.viewport);
        let live = match Self::spawn_live_handles(
            Arc::clone(&ctx_arc),
            entry.telemetry.clone(),
            entry.flight_recorder.clone(),
            engine_epoch,
        )
        .await
        {
            Ok(l) => l,
            Err(e) => {
                entry.flight_recorder.evict_on_hibernation();
                drop(entry);
                drop(cap_guard);
                let _ = ctx_arc.dispose().await;
                self.close_session(&child_sid).await;
                return Err(e);
            }
        };

        let _ = live.page.set_allow_popups(true).await;
        if let Some((color_scheme, locale, timezone_id)) = inherited_emulation.as_ref() {
            // Locale, timezone and colour scheme are context-wide in Playwright.
            let _ = live
                .page
                .apply_emulation(color_scheme.as_deref(), locale.as_deref(), timezone_id.as_deref())
                .await;
        }
        entry.test_emulation = inherited_emulation;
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
        if let Some(ref rv) = record_video {
            match crate::video::VideoRecorder::start(
                Arc::clone(&live.page),
                rv,
                &entry.viewport,
            )
            .await
            {
                Ok(rec) => {
                    entry.video_recorder = Some(rec);
                }
                Err(e) => {
                    warn!("failed to start video recording for child session {child_sid}: {e}");
                }
            }
        }
        entry.state = TabLifecycleState::Hot;
        entry.live = Some(live);
        entry.sync_meta();
        drop(entry);
        drop(cap_guard);

        let parent_arc = { self.sessions.read().await.get(&root_parent_sid).cloned() };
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
                    entry.flight_recorder.evict_on_hibernation();
                    // Capacity checks read the shared metadata: this session is not hot anymore.
                    entry.sync_meta();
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
            let current_epoch = self.engine_epoch_for(entry.engine_kind);
            let engine_alive = self.engine_is_alive(entry.engine_kind).await;
            if live.engine_epoch != current_epoch || !engine_alive {
                if let Some(stale) = entry.live.take() {
                    stale._event_task.abort();
                }
                self.route_pages.write().await.remove(&entry.session_id);
                self.route_contexts.write().await.remove(&entry.session_id);
                entry.state = TabLifecycleState::Cold;
                entry.flight_recorder.evict_on_hibernation();
                entry.sync_meta();
            }
        }

        if let Some(ref live) = entry.live {
            if entry.state == TabLifecycleState::Frozen {
                let _ = live.page.set_lifecycle_state(LifecycleState::Active).await;
                entry.state = TabLifecycleState::Hot;
            }
            entry.flight_recorder.activate(
                &entry.session_id,
                entry.engine_kind,
                &entry.viewport,
            );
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

        // Session is COLD (either newly created or hibernated). Claim capacity & engine,
        // retrying once if the browser died right as we claimed its context.
        let mut engine_epoch;
        let mut _reservation;
        let ctx = {
            let mut attempt = 0u8;
            loop {
                let cap_guard = self.capacity_lock.lock().await;
                self.ensure_hot_capacity(&entry.session_id).await?;
                let (engine, epoch) = self.ensure_engine_with_epoch(entry.engine_kind).await?;
                engine_epoch = epoch;
                _reservation = HotReservation::new(&self.hot_reservations);
                drop(cap_guard);

                match engine
                    .claim_context(ContextOptions {
                        viewport: entry.viewport.clone(),
                        extra_headers: BTreeMap::new(),
                        ignore_https_errors: entry.ignore_https_errors,
                        is_mobile: entry.is_mobile,
                        has_touch: entry.has_touch,
                        user_agent: entry.user_agent.clone(),
                        http_credentials: entry.http_credentials.clone(),
                        javascript_enabled: entry.javascript_enabled,
                    })
                    .await
                {
                    Ok(ctx) => break ctx,
                    Err(err) if err.code() == ErrorCode::EngineDisconnected && attempt == 0 => {
                        attempt += 1;
                        drop(_reservation);
                        self.force_restart_engine(entry.engine_kind, engine_epoch).await;
                    }
                    Err(err) => return Err(CodedAppError::from_engine(err)),
                }
            }
        };

        let saved_state: Option<HibernatedTabState> = if entry.session_id.starts_with("test-") {
            None
        } else {
            let hib_path = entry.hibernated_file.clone();
            tokio::task::spawn_blocking(move || {
                if !hib_path.exists() {
                    return None;
                }
                std::fs::read(&hib_path)
                    .ok()
                    .and_then(|b| rmp_serde::from_slice(&b).ok())
            })
            .await
            .ok()
            .flatten()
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
        entry.flight_recorder.activate(
            &entry.session_id,
            entry.engine_kind,
            &entry.viewport,
        );
        let live = match Self::spawn_live_handles(
            Arc::clone(&ctx_arc),
            entry.telemetry.clone(),
            entry.flight_recorder.clone(),
            engine_epoch,
        )
        .await
        {
            Ok(l) => l,
            Err(e) => {
                entry.flight_recorder.evict_on_hibernation();
                return Err(e);
            }
        };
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
        retention::consume_checkpoint(&self.paths, entry);
        drop(_reservation);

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
                    // A session reloaded from disk (daemon restart) has no ref table at all;
                    // rebuild it so `@N` targets resolve right after rehydration.
                    if entry.ref_map.is_empty() {
                        let _ = self
                            .refresh_refs_for_entry_with_reason(entry, false, "cold rehydration")
                            .await;
                    }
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
        self.refresh_refs_for_entry_with_reason(entry, full_page, "implicit ref refresh")
            .await
    }

    /// Rebuilds the `@ref` table, remembering the table the caller last saw and why it changed
    /// so a later stale `@N` can be explained (and re-mapped) instead of failing blind.
    pub async fn refresh_refs_for_entry_with_reason(
        &self,
        entry: &mut SessionEntry,
        full_page: bool,
        reason: &str,
    ) -> Result<Vec<ElementRefSummary>, CodedAppError> {
        let Some(ref live) = entry.live else {
            return Ok(Vec::new());
        };
        let raw = live
            .page
            .extract_interactive(full_page, self.config.vision.max_som_badges)
            .await
            .map_err(CodedAppError::from_engine)?;

        entry.begin_ref_rebuild(reason);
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
                test_id: extract_test_id_from_css(&item.fallback_css),
                disabled: item.disabled,
                checked: item.checked,
                x: item.x,
                y: item.y,
                width: item.width,
                height: item.height,
            });
        }
        if entry.flight_recorder.is_active() {
            if let Some(aria) = crate::flight_recorder::summarize_elements_as_aria(&raw) {
                entry
                    .flight_recorder
                    .record_snapshot(&entry.url, None, Some(&aria));
            }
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
        out_path: Option<CaptureOutput<'_>>,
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

        if full_page && entry.javascript_enabled {
            // Walk the page once so IntersectionObserver / lazy sections below the fold are
            // revealed before refs and pixels are captured. Bounded and best-effort.
            let _ = tokio::time::timeout(
                Duration::from_millis(2500),
                live.page
                    .eval_internal_json(playright_engine::dom_js::FULL_PAGE_PRESCROLL_JS, true),
            )
            .await;
        }

        let ref_reason = entry
            .next_ref_reason
            .take()
            .unwrap_or_else(|| "a later command".to_string());
        // A test's navigations need no refs: the runner reads the URL and status only. A frame
        // (a failure capture) still gets them, for its marks.
        let leased_for_a_test = entry.pinned && entry.session_id.starts_with("test-");
        let refs = if capture_frame || !leased_for_a_test {
            self.refresh_refs_for_entry_with_reason(entry, full_page, &ref_reason)
                .await?
        } else {
            Vec::new()
        };

        if capture_frame {
            let live = entry.live.as_ref().unwrap();
            let out_is_png = matches!(
                out_path,
                Some(CaptureOutput::Export(p) | CaptureOutput::Failure(p))
                    if p.to_ascii_lowercase().ends_with(".png")
            );
            let want_companion = !raw_only && out_path.is_none();

            // Chromium WebP fast-path: when `--no-som` WebP is requested, let Chromium encode
            // WebP directly in CDP instead of PNG -> base64 -> decode -> lossless WebP re-encode.
            let direct_webp = if raw_only && !out_is_png {
                live.page
                    .capture_frame_webp(
                        CaptureOptions {
                            full_page,
                            ..Default::default()
                        },
                        90,
                    )
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };

            let raw_frame = if direct_webp.is_none() {
                Some(
                    live.page
                        .capture_frame(CaptureOptions {
                            full_page,
                            ..Default::default()
                        })
                        .await
                        .map_err(CodedAppError::from_engine)?,
                )
            } else {
                None
            };

            entry.frame_counter += 1;
            let frame_counter = entry.frame_counter;
            let session_id_owned = entry.session_id.clone();
            let paths_clone = self.paths.clone();
            let elements_owned = if direct_webp.is_none() && (!raw_only || want_companion) {
                entry.last_elements.clone()
            } else {
                Vec::new()
            };
            let out_kind: Option<(bool, PathBuf)> = match out_path {
                None => None,
                Some(CaptureOutput::Failure(p)) => Some((true, PathBuf::from(p))),
                Some(CaptureOutput::Export(p)) => Some((false, PathBuf::from(p))),
            };

            let (dest, raw_dest_opt, width, height, frame_bytes, keyframe_webp_opt) =
                tokio::task::spawn_blocking(move || -> Result<_, CodedAppError> {
                    let vision_err = |e: playright_vision::VisionError| {
                        CodedAppError::simple(ErrorCode::EngineUnavailable, e.to_string(), false)
                    };
                    let (primary_bytes, width, height, companion, is_webp) =
                        if let Some((webp_bytes, w, h)) = direct_webp {
                            (webp_bytes, w, h, None, true)
                        } else {
                            let raw_frame = raw_frame.expect("captured frame");
                            if out_is_png {
                                let encoded = playright_vision::annotate_and_encode_png_frame(
                                    &raw_frame,
                                    &elements_owned,
                                    !raw_only,
                                )
                                .map_err(vision_err)?;
                                (encoded.bytes, encoded.width, encoded.height, None, false)
                            } else if want_companion {
                                let (raw, som) =
                                    playright_vision::annotate_and_encode_dual_webp_frame(
                                        raw_frame,
                                        &elements_owned,
                                    )
                                    .map_err(vision_err)?;
                                (som.webp_bytes, som.width, som.height, Some(raw), true)
                            } else {
                                let single = playright_vision::annotate_and_encode_webp_frame(
                                    &raw_frame,
                                    &elements_owned,
                                    !raw_only,
                                )
                                .map_err(vision_err)?;
                                (single.webp_bytes, single.width, single.height, None, true)
                            }
                        };

                    let dest = match &out_kind {
                        Some((_, custom)) => custom.clone(),
                        None => {
                            let dir = paths_clone.frames_dir.join(&session_id_owned);
                            let _ = std::fs::create_dir_all(&dir);
                            dir.join(format!("{frame_counter:04}.webp"))
                        }
                    };
                    if let Some(parent) = dest.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let dest = match &out_kind {
                        None => {
                            retention::artifact(&paths_clone, Kind::Frames, &dest, &primary_bytes)
                        }
                        Some((true, _)) => {
                            retention::write(&paths_clone, Kind::Results, &dest, &primary_bytes)
                                .map(|_| dest.clone())
                        }
                        Some((false, _)) => {
                            std::fs::write(&dest, &primary_bytes).map(|_| dest.clone())
                        }
                    }
                    .map_err(|e| {
                        CodedAppError::simple(
                            ErrorCode::InvalidRequest,
                            format!("failed to write screenshot {}: {e}", dest.display()),
                            false,
                        )
                    })?;

                    let mut raw_dest_str = None;
                    if let Some(raw) = companion {
                        let raw_dest = dest.with_extension("raw.webp");
                        if let Ok(actual_raw) = retention::artifact(
                            &paths_clone,
                            Kind::Frames,
                            &raw_dest,
                            &raw.webp_bytes,
                        ) {
                            raw_dest_str = Some((
                                actual_raw.to_string_lossy().to_string(),
                                raw.webp_bytes.len() as u64,
                            ));
                        }
                    }
                    let frame_len = primary_bytes.len() as u64;
                    let keyframe_webp = if is_webp { Some(primary_bytes) } else { None };
                    Ok((dest, raw_dest_str, width, height, frame_len, keyframe_webp))
                })
                .await
                .map_err(|e| {
                    CodedAppError::simple(
                        ErrorCode::EngineUnavailable,
                        format!("vision task failed: {e}"),
                        false,
                    )
                })??;

            let extra_raw_bytes = raw_dest_opt.as_ref().map_or(0, |(_, b)| *b);
            self.note_retention_bytes(frame_bytes.saturating_add(extra_raw_bytes));
            entry.last_raw_frame_path = raw_dest_opt.map(|(p, _)| p);
            entry.last_frame_path = Some(dest.to_string_lossy().to_string());
            entry.last_frame_w = Some(width);
            entry.last_frame_h = Some(height);
            entry.last_frame_bytes = Some(frame_bytes);
            if let Some(ref webp_bytes) = keyframe_webp_opt {
                entry
                    .flight_recorder
                    .record_keyframe(webp_bytes, width, height, None);
            }
        }

        entry.sync_meta();
        // The refs below go back to the caller, so its view of the table is current again.
        entry.refs_unseen = false;
        entry.seen_ref_url = Some(entry.url.clone());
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
            http_status: None,
            frame_path: entry.last_frame_path.clone(),
            raw_frame_path: if capture_frame { entry.last_raw_frame_path.clone() } else { None },
            frame_width: entry.last_frame_w,
            frame_height: entry.last_frame_h,
            frame_bytes: entry.last_frame_bytes,
            viewport_width: Some(entry.viewport.width),
            viewport_height: Some(entry.viewport.height),
            refs,
            batch_steps_completed,
        })
    }

    /// Last-resort failure evidence: a plain viewport capture with no ref extraction or
    /// overlays, bounded to 3s. Returns the written frame path.
    pub async fn capture_plain_failure_frame(&self, entry: &mut SessionEntry) -> Option<String> {
        let live = entry.live.as_ref()?;
        let frame = tokio::time::timeout(
            Duration::from_secs(3),
            live.page.capture_frame(CaptureOptions::default()),
        )
        .await
        .ok()?
        .ok()?;
        let encoded = playright_vision::annotate_and_encode_webp_frame(&frame, &[], false).ok()?;
        let dir = self.paths.frames_dir.join(&entry.session_id);
        std::fs::create_dir_all(&dir).ok()?;
        entry.frame_counter += 1;
        let dest = dir.join(format!("{:04}.webp", entry.frame_counter));
        let dest = retention::artifact(&self.paths, Kind::Frames, &dest, &encoded.webp_bytes).ok()?;
        let path = dest.to_string_lossy().to_string();
        entry.last_frame_path = Some(path.clone());
        entry.last_raw_frame_path = None;
        entry.last_frame_w = Some(encoded.width);
        entry.last_frame_h = Some(encoded.height);
        entry.last_frame_bytes = Some(encoded.webp_bytes.len() as u64);
        entry.flight_recorder.record_keyframe(
            &encoded.webp_bytes,
            encoded.width,
            encoded.height,
            None,
        );
        entry.sync_meta();
        Some(path)
    }

    pub async fn resolve_action_target(
        &self,
        entry: &mut SessionEntry,
        target: &str,
        force: bool,
        timeout_ms: u64,
    ) -> Result<(f64, f64, Option<i64>, Option<String>), CodedAppError> {
        let parsed = parse_target_descriptor(entry, target).map_err(|e| *e)?;

        let ap_res = {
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
            res
        };
        let near_matches = if matches!(ap_res, ActionPointResult::NotFound | ActionPointResult::Ambiguous { .. }) {
            // For a ref, suggest by what the ref was — its number says nothing about the page.
            // Read before the lookup below rebuilds the table and gives `@N` another meaning.
            let query = match target.strip_prefix('@').and_then(|n| n.parse::<u32>().ok()) {
                Some(id) => entry.ref_map.get(&id).map(|rt| rt.name.clone()).unwrap_or_default(),
                None => target.to_string(),
            };
            // Without a prior `snap` there is nothing to suggest from; look at the page now.
            // Best effort and bounded: on a page whose main thread never yields, the lookup
            // would otherwise wait out the engine's call timeout.
            if entry.last_elements.is_empty() {
                let _ = tokio::time::timeout(
                    Duration::from_millis(timeout_ms.clamp(500, 2000)),
                    self.refresh_refs_for_entry_with_reason(entry, false, "near-match lookup"),
                )
                .await;
            }
            let mut near = compute_near_matches(&entry.last_elements, &query);
            near.retain(|m| entry.ref_is_disclosable(m.ref_id));
            entry.disclosed_refs.extend(near.iter().map(|m| m.ref_id));
            near
        } else {
            Vec::new()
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
            // The candidates are listed so the caller can pick one. For a ref this happens after
            // the page was rebuilt and several controls now answer to its role and name.
            ActionPointResult::Ambiguous { count } => Err(CodedAppError::with_details(
                if target.starts_with('@') { ErrorCode::StaleRef } else { ErrorCode::StrictModeViolation },
                if target.starts_with('@') {
                    format!("ref '{target}' can no longer be told apart: {count} controls share its role and name since the page was rebuilt — run `playright snap`")
                } else {
                    format!(
                        "target '{target}' is ambiguous: it matches {count} elements. Add a name (role=button[name=\"…\"]) or use an @N ref from `snap`"
                    )
                },
                false,
                CodedAppErrorDetails {
                    near_matches: if near_matches.is_empty() { None } else { Some(near_matches) },
                    snapshot_path: entry.last_frame_path.clone(),
                    ..Default::default()
                },
            )),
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
                format!(
                    "target '{target}' did not stabilize within {timeout_ms}ms (still moving or its page-side check never returned; pass --force to skip the stability check)"
                ),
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
                let outcome = {
                    let (failed_epoch, first) = {
                        let live = entry.live.as_ref().unwrap();
                        (live.engine_epoch, live.page.navigate(&opts.url, timeout).await)
                    };
                    match first {
                        Ok(o) => o,
                        Err(err) if err.code() == ErrorCode::EngineDisconnected => {
                            self.force_restart_engine(entry.engine_kind, failed_epoch).await;
                            let _ = self
                                .ensure_session_hot(
                                    entry,
                                    opts.engine,
                                    opts.as_profile.as_deref(),
                                    opts.viewport.as_ref(),
                                    true,
                                )
                                .await?;
                            let live = entry.live.as_ref().unwrap();
                            live.page
                                .navigate(&opts.url, timeout)
                                .await
                                .map_err(CodedAppError::from_engine)?
                        }
                        Err(err) => return Err(CodedAppError::from_engine(err)),
                    }
                };
                let (outcome, settle) = {
                    let live = entry.live.as_ref().unwrap();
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
                let settled_url = match entry.live {
                    Some(ref live) => live
                        .page
                        .current_url()
                        .await
                        .unwrap_or_else(|_| outcome.final_url.clone()),
                    None => outcome.final_url.clone(),
                };
                entry.url = settled_url.clone();
                entry.title = outcome.title;
                entry.record_action(
                    RecordedActionKind::Goto {
                        url: opts.url.clone(),
                    },
                    url_before,
                    settled_url,
                );
                let reason = format!("open {}", entry.url);
                self.refresh_refs_for_entry_with_reason(entry, false, &reason)
                    .await?;
                // Any pre-batch table belonged to the page we just left: if a later unrequested
                // redirect clears `batch_explicit_nav`, that old page must never validate `@N`
                // on the redirect's landing page (#83).
                entry.prev_ref_url = None;
                // The caller navigated on purpose: the rest of this batch addresses the new
                // page's refs knowingly.
                entry.batch_explicit_nav = true;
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
                let secret_before =
                    typed_field_is_secret(live.page.as_ref(), Some((bnid, css.as_deref()))).await;
                live.page
                    .fill_target(x, y, bnid, css.as_deref(), &opts.value, opts.clear)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                let secret = secret_before
                    || focused_field_is_secret(live.page.as_ref()).await
                    || crate::recorder::value_looks_secret(&opts.value);
                entry.record_action(
                    RecordedActionKind::Fill {
                        locator_ts: loc_ts,
                        value: if secret { String::new() } else { opts.value.clone() },
                        secret,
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
                let secret_before =
                    typed_field_is_secret(live.page.as_ref(), Some((bnid, css.as_deref()))).await;
                live.page
                    .mouse_click(x, y, MouseButton::Left, 1)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                let secret_focused_before = typed_field_is_secret(live.page.as_ref(), None).await;
                live.page
                    .type_text(&opts.text, opts.delay_ms)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                let secret = secret_before
                    || secret_focused_before
                    || focused_field_is_secret(live.page.as_ref()).await
                    || crate::recorder::value_looks_secret(&opts.text);
                entry.record_action(
                    RecordedActionKind::Type {
                        locator_ts: loc_ts,
                        text: if secret { String::new() } else { opts.text.clone() },
                        secret,
                    },
                    url_before.clone(),
                    url_before,
                );
                Ok((true, None))
            }
            BatchStep::Press(opts) => {
                let mut loc_ts = None;
                let mut target_secret = false;
                if let Some(ref t) = opts.target {
                    let (x, y, bnid, css) = self
                        .resolve_action_target(entry, t, false, default_timeout)
                        .await?;
                    loc_ts = Some(self.compute_ts_locator(entry, bnid, css.as_deref(), t).await);
                    let live = entry.live.as_ref().unwrap();
                    target_secret = typed_field_is_secret(live.page.as_ref(), Some((bnid, css.as_deref()))).await;
                    live.page
                        .mouse_click(x, y, MouseButton::Left, 1)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                }
                let (settle, url_after, secret_key) = {
                    let live = entry.live.as_ref().unwrap();
                    let char_key = is_character_key(&opts.key);
                    let mut secret_key = char_key
                        && (target_secret || typed_field_is_secret(live.page.as_ref(), None).await);
                    live.page
                        .key_press(&opts.key)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                    if char_key && !secret_key {
                        secret_key = focused_field_is_secret_after_press(live.page.as_ref()).await;
                    }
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
                    (settle, url_after, secret_key)
                };
                entry.url = url_after.clone();
                entry.record_action(
                    if secret_key {
                        // A character typed into a credential field: never keep the key.
                        RecordedActionKind::Type {
                            locator_ts: loc_ts.unwrap_or_else(|| crate::recorder::FOCUS_LOCATOR_TS.to_string()),
                            text: String::new(),
                            secret: true,
                        }
                    } else {
                        RecordedActionKind::Press { locator_ts: loc_ts, key: opts.key.clone() }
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
                let secret =
                    typed_field_is_secret(live.page.as_ref(), Some((bnid, css.as_deref()))).await;
                live.page
                    .select_options(bnid, css.as_deref(), &[], std::slice::from_ref(&opts.value))
                    .await
                    .map_err(CodedAppError::from_engine)?;
                entry.record_action(
                    RecordedActionKind::Select {
                        locator_ts: loc_ts,
                        value: if secret { String::new() } else { opts.value.clone() },
                        secret,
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
                // Bounded by the batch's `--timeout`, like every other step.
                let budget = opts.timeout_ms.unwrap_or(default_timeout);
                tokio::time::timeout(Duration::from_millis(budget), live.page.eval_json(&opts.expression, true))
                    .await
                    .map_err(|_| {
                        CodedAppError::simple(
                            ErrorCode::ScriptEvaluationError,
                            format!("eval did not finish within {budget}ms"),
                            true,
                        )
                    })?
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
        let chrom_binary = chrom_opt
            .as_ref()
            .map(|eng| eng.launch_config().binary_path.to_string_lossy().to_string());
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

        let ios_opt = { self.ios_safari_engine.read().await.clone() };
        let ios_health = if let Some(eng) = ios_opt {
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
        let webkit_pid = wk_health
            .as_ref()
            .and_then(|h| h.pid)
            .or_else(|| ios_health.as_ref().and_then(|h| h.pid));
        let webkit_rss = wk_health.as_ref().map(|h| h.tree_rss_bytes).unwrap_or(0)
            + ios_health.as_ref().map(|h| h.tree_rss_bytes).unwrap_or(0);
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
            launch_info: Some(DaemonLaunchInfo {
                executable_path: chrom_binary.or_else(|| {
                    let bp = &self.config.engines.chromium.binary_path;
                    (!bp.is_empty() && bp != "auto").then(|| bp.clone())
                }),
                channel: self.config.engines.chromium.channel.clone(),
                headless: self.config.engines.chromium.headless,
                devtools: self.config.engines.chromium.devtools,
                args: self.config.engines.chromium.extra_args.clone(),
                proxy_server: self.config.engines.chromium.proxy_server.clone(),
                proxy_bypass: self.config.engines.chromium.proxy_bypass.clone(),
                has_custom_env: !self.config.engines.chromium.env.is_empty(),
                has_ignore_default_args: !matches!(
                    self.config.engines.chromium.ignore_default_args,
                    IgnoreDefaultArgs::None
                ),
            }),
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
                let opt = { self.sessions.read().await.get(target_id).cloned() };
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
            let removed = self.sessions.write().await.remove(target_id);
            if let Some(arc) = removed {
                let mut entry = arc.lock().await;
                let parent_opt = entry.parent_session_id.take();
                if let Some(mut rec) = entry.video_recorder.take() {
                    let _ = rec.finalize().await;
                }
                if let Some(live) = entry.live.take() {
                    live._event_task.abort();
                    let _ = live.context.dispose().await;
                }
                entry.flight_recorder.evict_on_hibernation();
                retention::consume_checkpoint(&self.paths, &mut entry);
                retention::close_frames(&self.paths, target_id);
                drop(entry);
                if let Some(parent_sid) = parent_opt {
                    let p_opt = { self.sessions.read().await.get(&parent_sid).cloned() };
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

    pub async fn close_all_sessions(&self, peer_pid: Option<u32>) -> usize {
        let to_close: Vec<String> = {
            let fast = self.fast_sessions.read().await;
            fast.iter()
                .filter_map(|(sid, handle)| {
                    let owner = handle.meta.read().ok().and_then(|m| m.lease_owner_pid);
                    if owner.is_none() || owner == peer_pid {
                        Some(sid.clone())
                    } else {
                        None
                    }
                })
                .collect()
        };
        let mut count = 0;
        for sid in to_close {
            if self.close_session(&sid).await {
                count += 1;
            }
        }
        count
    }

    pub async fn navigate_history(
        &self,
        entry: &mut SessionEntry,
        direction: HistoryDirection,
        timeout_ms: u64,
        strict_settle: bool,
        wait_until: Option<&str>,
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
        if !strict_settle && matches!(wait_until, Some("load" | "domcontentloaded" | "commit")) {
            // The engine returns once the document is interactive; `load` also waits for
            // subresources, as after `open`.
            if wait_until == Some("load")
                && !crate::settle::wait_for_load_event(live.page.as_ref(), timeout_ms).await
            {
                return Err(CodedAppError::simple(
                    ErrorCode::NavigationTimeout,
                    format!("history navigation did not reach the load event within {timeout_ms}ms"),
                    true,
                ));
            }
            return Ok((true, None));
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
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.paths.frames_dir.join(session_id).join("engine-diff"));
        let yiq_threshold = opts.threshold.clamp(0.01, 1.0);
        let paths_clone = self.paths.clone();
        let has_custom_out = opts.out_dir.is_some();
        let (chromium_frame_path, webkit_frame_path, diff_frame_path, diff, written_bytes) =
            tokio::task::spawn_blocking(move || -> Result<_, CodedAppError> {
                let _ = std::fs::create_dir_all(&out_dir);
                let write_diff = |p: &Path, data: &[u8]| -> Result<PathBuf, CodedAppError> {
                    let res = if has_custom_out {
                        std::fs::write(p, data).map(|_| p.to_path_buf())
                    } else {
                        retention::artifact(&paths_clone, Kind::Frames, p, data)
                    };
                    res.map_err(|e| {
                        CodedAppError::simple(
                            ErrorCode::InvalidRequest,
                            format!("failed to write {}: {e}", p.display()),
                            false,
                        )
                    })
                };
                let chromium_frame_path = write_diff(&out_dir.join("chromium.webp"), &chrom_webp)?;
                let webkit_frame_path = write_diff(&out_dir.join("webkit.webp"), &wk_webp)?;
                let diff = playright_vision::diff_webp_images_normalized(
                    &chrom_webp,
                    &wk_webp,
                    yiq_threshold,
                )
                .map_err(|e| {
                    CodedAppError::simple(ErrorCode::EngineUnavailable, e.to_string(), false)
                })?;
                let diff_frame_path =
                    write_diff(&out_dir.join("engine-diff.webp"), &diff.diff_webp_bytes)?;
                let written =
                    (chrom_webp.len() + wk_webp.len() + diff.diff_webp_bytes.len()) as u64;
                Ok((chromium_frame_path, webkit_frame_path, diff_frame_path, diff, written))
            })
            .await
            .map_err(|e| {
                CodedAppError::simple(
                    ErrorCode::EngineUnavailable,
                    format!("diff task failed: {e}"),
                    false,
                )
            })??;
        self.note_retention_bytes(written_bytes);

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
        self.worker_budget.close();
        let _ = std::fs::remove_file(self.paths.runtime_dir.join(crate::top::SOCKET));
        let _ = std::fs::remove_file(self.paths.runtime_dir.join(crate::budget::SOCKET));
        self.web_servers.lock().await.shutdown().await;
        let _ = std::fs::remove_file(self.paths.runtime_dir.join(crate::web_server::SOCKET));
        self.route_pages.write().await.clear();
        self.route_contexts.write().await.clear();
        self.fast_sessions.write().await.clear();
        let drained: Vec<Arc<Mutex<SessionEntry>>> = {
            let mut map = self.sessions.write().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for arc in drained {
            let mut entry = arc.lock().await;
            if entry.pinned && entry.session_id.starts_with("test-") {
                if let Some(live) = entry.live.take() {
                    live._event_task.abort();
                    let _ = live.context.dispose().await;
                }
                entry.flight_recorder.evict_on_hibernation();
                retention::consume_checkpoint(&self.paths, &mut entry);
                retention::close_frames(&self.paths, &entry.session_id);
            } else if entry.live.is_some() {
                // Persist non-test live tabs to 0600 msgpack checkpoints before shutting down engines.
                self.dehydrate_entry(&mut entry).await;
            }
            // Existing Cold sessions keep their `.msgpack` checkpoint intact on disk.
        }
        if let Some(eng) = self.chromium_engine.write().await.take() {
            let _ = eng.shutdown().await;
        }
        if let Some(profile) = self.chromium_profile_dir.lock().await.take() {
            retention::discard(&self.paths, &profile, Kind::Profiles);
        }
        if let Some(eng) = self.webkit_engine.write().await.take() {
            let _ = eng.shutdown().await;
        }
        if let Some(eng) = self.ios_safari_engine.write().await.take() {
            let _ = eng.shutdown().await;
        }
        if let Some(dl) = playright_engine::DOWNLOAD_ROOT.get() {
            retention::discard(&self.paths, dl, Kind::Downloads);
        }
        let _ = std::fs::remove_file(&self.paths.socket_path);
        let _ = std::fs::remove_file(&self.paths.pid_path);
        self.shutdown_notify.notify_waiters();
    }
}

pub async fn sweeper_loop(state: Arc<DaemonState>) {
    let sweep_ms = std::env::var("PLAYRIGHT_SWEEP_INTERVAL_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|v| v.clamp(20, 60_000))
        .unwrap_or(2_000);
    let mut interval = tokio::time::interval(Duration::from_millis(sweep_ms));
    let mut last_gc = None::<Instant>;
    let mut last_active_gc = None::<Instant>;
    const ACTIVE_RETENTION_COOLDOWN_SECS: u64 = 20;
    const ACTIVE_RETENTION_DIRTY_WATERMARK_BYTES: u64 = 4 * 1024 * 1024;
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = state.shutdown_notify.notified() => break,
        }

        let _ = state.ensure_hot_capacity("").await;

        let arcs: Vec<Arc<Mutex<SessionEntry>>> =
            { state.sessions.read().await.values().cloned().collect() };

        let active_servers = state.web_servers.lock().await.sweep().await;
        let workers_idle = state.worker_budget.available_permits() == state.config.daemon.max_workers;
        let idle = state.idle_secs();
        let shutting_down = workers_idle
            && !active_servers
            && arcs.is_empty()
            && state.config.daemon.idle_timeout_secs > 0
            && idle >= state.config.daemon.idle_timeout_secs;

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
                    entry.flight_recorder.evict_on_hibernation();
                    entry.sync_meta();
                    debug!("Froze idle session '{}'", entry.session_id);
                }
            }
        }

        // Keep the frame and log budgets effective even under continuous traffic (§6.3),
        // gated by a >=20s cooldown or 4 MiB written-bytes watermark so active runs do not
        // re-walk disk every 2s. Full passes (including browser dirs) wait for quiet periods.
        let full = shutting_down || (idle >= 2 && last_gc.is_none_or(|t| t.elapsed().as_secs() >= 30));
        let active_due = idle < 2
            && (state.retention_dirty_bytes.load(Ordering::Relaxed)
                >= ACTIVE_RETENTION_DIRTY_WATERMARK_BYTES
                || last_active_gc
                    .is_none_or(|t| t.elapsed().as_secs() >= ACTIVE_RETENTION_COOLDOWN_SECS));
        if full || active_due {
            let now = Instant::now();
            if full {
                last_gc = Some(now);
            }
            last_active_gc = Some(now);
            state.retention_dirty_bytes.store(0, Ordering::Relaxed);
            let st = Arc::clone(&state);
            let _ = tokio::task::spawn_blocking(move || {
                if let Err(e) = retention::maintain(&st, full) {
                    warn!("disk cleanup skipped: {e}");
                }
            }).await;
        }
        if shutting_down
            && state.worker_budget.available_permits() == state.config.daemon.max_workers
            && !state.web_servers.lock().await.sweep().await
            && state.sessions.read().await.is_empty()
            && state.idle_secs() >= state.config.daemon.idle_timeout_secs
        {
            info!("Daemon idle timeout ({idle}s) with 0 sessions; shutting down");
            state.shutdown().await;
            break;
        }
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

fn strip_matching_quotes(raw: &str) -> &str {
    let t = raw.trim();
    for q in ['"', '\''] {
        if t.len() >= 2 && t.starts_with(q) && t.ends_with(q) {
            return &t[1..t.len() - 1];
        }
    }
    t
}

/// Parses the part after `role=` into `(role, name, exact)`.
///
/// Accepts Playwright-style `button[name="Accept"]` (double, single or no quotes, optional
/// `[exact]` / `[exact=true]`), the legacy `button:Accept`, and a bare `button`.
fn parse_role_target(spec: &str) -> Option<(String, Option<String>, bool)> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    let valid_role = |r: &str| !r.is_empty() && r.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');

    // `button:Save [draft]` is the legacy colon form, not a malformed bracket form.
    let colon = spec.find(':');
    let bracket = spec.find('[').filter(|b| colon.is_none_or(|c| *b < c));
    if let Some(open) = bracket {
        let role = spec[..open].trim();
        if !valid_role(role) {
            return None;
        }
        let mut name: Option<String> = None;
        let mut exact = false;
        let mut rest = &spec[open..];
        while let Some(inner_start) = rest.strip_prefix('[') {
            // Find the closing bracket, skipping over a quoted value that may contain `]`.
            let mut quote: Option<char> = None;
            let mut close: Option<usize> = None;
            for (idx, ch) in inner_start.char_indices() {
                match quote {
                    Some(q) if ch == q => quote = None,
                    Some(_) => {}
                    None if ch == '"' || ch == '\'' => quote = Some(ch),
                    None if ch == ']' => {
                        close = Some(idx);
                        break;
                    }
                    None => {}
                }
            }
            let close = close?;
            let attr = inner_start[..close].trim();
            let (key, value) = match attr.split_once('=') {
                Some((k, v)) => (k.trim(), Some(strip_matching_quotes(v))),
                None => (attr, None),
            };
            match key.to_ascii_lowercase().as_str() {
                "name" => name = Some(value.unwrap_or_default().to_string()),
                "exact" => exact = !matches!(value, Some(v) if v.eq_ignore_ascii_case("false")),
                _ => return None,
            }
            rest = inner_start[close + 1..].trim_start();
        }
        if !rest.is_empty() {
            return None;
        }
        return Some((role.to_ascii_lowercase(), name, exact));
    }

    if let Some((role, name)) = spec.split_once(':') {
        let role = role.trim();
        if !valid_role(role) {
            return None;
        }
        return Some((
            role.to_ascii_lowercase(),
            Some(strip_matching_quotes(name).to_string()),
            false,
        ));
    }

    valid_role(spec).then(|| (spec.to_ascii_lowercase(), None, false))
}

/// Extracts a `data-testid` value from a generated `fallback_css` selector such as
/// `[data-testid="save-btn"]`. Restricted to `data-testid` (PlayRight's default
/// `testIdAttribute`) so `data-cy`/`data-qa`/`data-test` are not emitted as `getByTestId(...)`.
pub(crate) fn extract_test_id_from_css(css: &str) -> Option<String> {
    let needle = "[data-testid=\"";
    let start = css.find(needle)?;
    let rest = &css[start + needle.len()..];
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else if ch == '"' {
            return (!out.is_empty()).then_some(out);
        } else {
            out.push(ch);
        }
    }
    None
}

fn summary_at(elements: &[InteractiveElementRaw], idx: usize) -> ElementRefSummary {
    let el = &elements[idx];
    ElementRefSummary {
        ref_id: (idx + 1) as u32,
        role: el.role.clone(),
        name: el.name.clone(),
        value: el.value.clone(),
        placeholder: el.placeholder.clone(),
        test_id: extract_test_id_from_css(&el.fallback_css),
        disabled: el.disabled,
        checked: el.checked,
        x: el.x,
        y: el.y,
        width: el.width,
        height: el.height,
    }
}

/// Builds the `StaleRef` error for an `@N` the caller can no longer use: says what rebuilt the
/// table, what `@N` used to be, and where that element lives now.
fn stale_ref_error(entry: &mut SessionEntry, ref_id: u32, target: &str) -> CodedAppError {
    let old = entry.prev_ref_map.get(&ref_id).cloned();
    let reason = entry.last_ref_reason.clone();
    let remapped_idx = old.as_ref().and_then(|o| {
        entry
            .last_elements
            .iter()
            .position(|el| el.role == o.role && el.name == o.name && !o.name.is_empty())
            // "now @N" is only said when a single control answers to that role and name.
            .filter(|_| {
                entry.last_elements.iter().filter(|el| el.role == o.role && el.name == o.name).count() == 1
            })
            .or_else(|| {
                // Unnamed controls can only be followed by their CSS path.
                if !o.name.is_empty() {
                    return None;
                }
                // …and only when that path names the element by stable identity, not its position.
                if !playright_engine::dom_js::is_stable_css_selector(&o.fallback_css) {
                    return None;
                }
                entry
                    .last_elements
                    .iter()
                    .position(|el| el.role == o.role && el.fallback_css == o.fallback_css)
            })
    });

    // A ref the guard would refuse again is never named as the successor.
    let remapped_idx = remapped_idx.filter(|idx| entry.ref_is_disclosable(*idx as u32 + 1));

    let detail = match (&old, remapped_idx, &reason) {
        (Some(o), Some(idx), Some(r)) => format!(
            "refs rebuilt by: {r}; previously [{}] {:?} — now @{}",
            o.role,
            o.name,
            idx + 1
        ),
        (Some(o), None, Some(r)) => format!(
            "refs rebuilt by: {r}; previously [{}] {:?} — no longer on the page; {} visible refs now available — run `playright snap` or inspect Near matches below",
            o.role,
            o.name,
            entry.ref_map.len()
        ),
        (_, _, Some(r)) => format!(
            "refs rebuilt by: {r}; {} visible refs now available — run `playright snap` or inspect Near matches below",
            entry.ref_map.len()
        ),
        _ => "run `playright snap` to refresh refs".to_string(),
    };

    let mut near: Vec<ElementRefSummary> = Vec::new();
    if let Some(idx) = remapped_idx {
        near.push(summary_at(&entry.last_elements, idx));
    }
    if let Some(ref o) = old {
        for m in compute_near_matches(&entry.last_elements, &o.name) {
            if near.len() < 3 && !near.iter().any(|n| n.ref_id == m.ref_id) {
                near.push(m);
            }
        }
    }

    // Only the refs named in this diagnostic are now known to the caller; any other `@N`
    // from its old table stays guarded. A ref that would be refused again is not listed.
    near.retain(|m| entry.ref_is_disclosable(m.ref_id));
    entry.disclosed_refs.extend(near.iter().map(|m| m.ref_id));
    CodedAppError::with_details(
        ErrorCode::StaleRef,
        format!("unknown ref '{target}' ({detail})"),
        true,
        CodedAppErrorDetails {
            near_matches: if near.is_empty() { None } else { Some(near) },
            snapshot_path: entry.last_frame_path.clone(),
            ..Default::default()
        },
    )
}

fn parse_target_descriptor(entry: &mut SessionEntry, target: &str) -> Result<ParsedTarget, Box<CodedAppError>> {
    if let Some(stripped) = target.strip_prefix('@') {
        let ref_id = stripped.parse::<u32>().map_err(|_| {
            Box::new(CodedAppError::simple(
                ErrorCode::InvalidRequest,
                format!("invalid ref syntax '{target}', expected @<number>"),
                false,
            ))
        })?;
        let Some(rt) = entry.ref_map.get(&ref_id).cloned() else {
            return Err(Box::new(stale_ref_error(entry, ref_id, target)));
        };
        // Refs were rebuilt behind the caller's back (failed batch, mid-batch redirect): if `@N`
        // now names a different control than the one the caller saw, refuse instead of acting
        // on the wrong element.
        if entry.refs_unseen && !entry.batch_explicit_nav && !entry.disclosed_refs.contains(&ref_id) {
            // A ref the caller never saw at all (no previous table had it) is a guess too. Same
            // number, role and name is only the same control when it is the same DOM node, or
            // when that role and name designate a single control in both tables: one "Delete"
            // among several, or a control without a name, cannot be told from its neighbours.
            let unique = |table: &HashMap<u32, RefTarget>| {
                table.values().filter(|other| other.role == rt.role && other.name == rt.name).count() == 1
            };
            let same = entry.prev_ref_map.get(&ref_id).is_some_and(|old| {
                old.role == rt.role
                    && old.name == rt.name
                    && match (old.backend_node_id, rt.backend_node_id) {
                        (Some(a), Some(b)) if a == b => true,
                        _ => {
                            entry.prev_ref_url.as_deref() == Some(entry.url.as_str())
                                && !rt.name.is_empty()
                                && unique(&entry.prev_ref_map)
                                && unique(&entry.ref_map)
                        }
                    }
            });
            if !same {
                return Err(Box::new(stale_ref_error(entry, ref_id, target)));
            }
        }
        let stable_css = playright_engine::dom_js::is_stable_css_selector(&rt.fallback_css);
        let stable_anchor = playright_engine::dom_js::stable_css_anchor(&rt.fallback_css);
        let namesakes = entry
            .ref_map
            .values()
            .filter(|other| other.role == rt.role && other.name == rt.name)
            .count();
        let anchor_unique = stable_anchor.is_some_and(|anc| {
            entry
                .ref_map
                .values()
                .filter(|other| {
                    other.role == rt.role
                        && other.name == rt.name
                        && playright_engine::dom_js::stable_css_anchor(&other.fallback_css)
                            == Some(anc)
                })
                .count()
                == 1
        });

        // The document was rebuilt (hibernation, daemon restart): recover by unique `(role, name)`,
        // by a stable non-positional CSS identity (`#id`, `[data-testid]`, `[name]`, safe `a[href]`,
        // or a non-positional descendant of a stable container), or by a unique `(anchor, role, name)`.
        // Genuinely positional unnamed controls or ambiguous namesakes are refused with `STALE_REF`.
        if entry.refs_rebound {
            if rt.role.contains('[') {
                return Err(Box::new(stale_ref_error(entry, ref_id, target)));
            }
            let role_name = if rt.name.is_empty() {
                if !stable_css {
                    return Err(Box::new(stale_ref_error(entry, ref_id, target)));
                }
                Some((format!("{}[bound-css]", rt.role), String::new()))
            } else if namesakes > 1 {
                if stable_css {
                    Some((format!("{}[bound-css]", rt.role), rt.name.clone()))
                } else if anchor_unique {
                    Some((format!("{}[bound-anchor]", rt.role), rt.name.clone()))
                } else {
                    return Err(Box::new(stale_ref_error(entry, ref_id, target)));
                }
            } else {
                Some((format!("{}[bound]", rt.role), rt.name.clone()))
            };
            return Ok(ParsedTarget {
                backend_node_id: rt.backend_node_id,
                fallback_css: Some(rt.fallback_css.clone()),
                role_name,
                text_query: None,
            });
        }

        // Live session: carry `[rebind-css]` / `[rebind-anchor]` hints so if the DOM node handle
        // is lost (e.g. a same-URL reload), both Chromium and WebKit enforce the same non-positional
        // recovery rules as after hibernation.
        let role_name = if rt.name.is_empty() {
            if rt.backend_node_id.is_some() && !rt.role.contains('[') {
                Some((format!("{}[rebind-css]", rt.role), String::new()))
            } else {
                None
            }
        } else if namesakes > 1 && !rt.role.contains('[') {
            if stable_css {
                Some((format!("{}[rebind-css]", rt.role), rt.name.clone()))
            } else if anchor_unique {
                Some((format!("{}[rebind-anchor]", rt.role), rt.name.clone()))
            } else {
                Some((format!("{}[rebind-css]", rt.role), rt.name.clone()))
            }
        } else {
            Some((rt.role.clone(), rt.name.clone()))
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
            text_query: Some(strip_matching_quotes(txt).to_string()),
        });
    }

    if let Some(role_spec) = target.strip_prefix("role=") {
        let Some((role, name, exact)) = parse_role_target(role_spec) else {
            return Err(Box::new(CodedAppError::simple(
                ErrorCode::InvalidRequest,
                format!(
                    "invalid role target '{target}', expected role=<role>[name=\"<name>\"] or role=<role>:<name>"
                ),
                false,
            )));
        };
        // `[exact]` travels to the page-side resolver as a suffix on the role token.
        let role_token = if exact { format!("{role}[exact]") } else { role };
        return Ok(ParsedTarget {
            backend_node_id: None,
            fallback_css: None,
            role_name: Some((role_token, name.unwrap_or_default())),
            text_query: None,
        });
    }

    Ok(ParsedTarget {
        backend_node_id: None,
        fallback_css: Some(target.to_string()),
        role_name: None,
        text_query: None,
    })
}

/// Reduces any target syntax (`text=…`, `role=r[name="…"]`, `role=r:…`, CSS, `@N`) to the
/// lowercase words worth comparing against element names and roles.
fn near_match_terms(query: &str) -> (String, Vec<String>) {
    let q = query.trim();
    let phrase = if let Some(txt) = q.strip_prefix("text=") {
        strip_matching_quotes(txt).to_string()
    } else if let Some(spec) = q.strip_prefix("role=") {
        match parse_role_target(spec) {
            Some((role, name, _)) => match name {
                Some(n) if !n.is_empty() => format!("{n} {role}"),
                _ => role,
            },
            None => spec.to_string(),
        }
    } else {
        q.trim_start_matches('@').to_string()
    };
    let phrase = phrase.to_lowercase();
    let words: Vec<String> = phrase
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 2 && !w.chars().all(|c| c.is_ascii_digit()))
        .map(ToString::to_string)
        .collect();
    (phrase.trim().to_string(), words)
}

/// Near matches for a locator that found nothing (or failed an assertion), from the live page.
pub async fn locator_near_matches(
    page: &dyn playright_engine::EnginePage,
    chain: &playright_protocol::LocatorChain,
) -> Vec<ElementRefSummary> {
    let phrase = chain.search_phrase();
    if phrase.trim().is_empty() {
        return Vec::new();
    }
    let raw = page.extract_interactive(false, 120).await.unwrap_or_default();
    compute_near_matches(&raw, &format!("text={phrase}"))
}

/// Is the field about to receive typed text a credential field? Asked BEFORE the action, on
/// the resolved target itself (or on the focused element when the action has no target):
/// pages move focus while a field is being filled (auto-advancing code boxes, card forms), so
/// the focused element after the action says nothing reliable.
///
/// Fails closed: when the page cannot be asked, the value is treated as a secret.
pub async fn typed_field_is_secret(
    page: &dyn playright_engine::EnginePage,
    target: Option<(Option<i64>, Option<&str>)>,
) -> bool {
    match target {
        Some((bnid, css)) => page.target_is_secret(bnid, css).await.unwrap_or(true),
        None => page.focused_field_is_secret(false).await.unwrap_or(true),
    }
}

/// Second look after the action, for fields that only became credential fields while being
/// filled. Additive only: it can mark a value secret, never clear the earlier verdict.
pub async fn focused_field_is_secret(page: &dyn playright_engine::EnginePage) -> bool {
    page.focused_field_is_secret(false).await.unwrap_or(false)
}

/// Post-`key_press` companion to `typed_field_is_secret(..., None)` (S-82-5): checks both the
/// previously focused element and the newly focused element so keys that mutate a field into a
/// secret or move focus into a secret field are never exported in clear.
pub async fn focused_field_is_secret_after_press(page: &dyn playright_engine::EnginePage) -> bool {
    page.focused_field_is_secret(true).await.unwrap_or(false)
}

fn is_non_typing_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "enter"
            | "numpadenter"
            | "tab"
            | "escape"
            | "esc"
            | "backspace"
            | "delete"
            | "insert"
            | "home"
            | "end"
            | "pageup"
            | "pagedown"
            | "arrowup"
            | "arrowdown"
            | "arrowleft"
            | "arrowright"
            | "shift"
            | "shiftleft"
            | "shiftright"
            | "control"
            | "controlleft"
            | "controlright"
            | "ctrl"
            | "alt"
            | "altleft"
            | "altright"
            | "option"
            | "altgraph"
            | "altgr"
            | "meta"
            | "metaleft"
            | "metaright"
            | "cmd"
            | "command"
            | "controlormeta"
            | "capslock"
            | "numlock"
            | "scrolllock"
            | "contextmenu"
            | "pause"
            | "printscreen"
    ) || (lower.len() >= 2
        && lower.starts_with('f')
        && lower[1..].chars().all(|c| c.is_ascii_digit()))
}

/// A key press that may type a character, asked only about a secret field: there everything
/// that is not plainly navigation or an allowlisted editing shortcut counts as typing (fail
/// closed). Uses the same chord parser as the engine (`parse_key_chord`).
///
/// - Any unknown modifier (`Foo+3`) counts as typing.
/// - `Control+Alt+<key>` (AltGr) counts as typing unless `<key>` is non-typing.
/// - Standard editing shortcuts (`Control`/`Meta` + `a`/`c`/`v`/`x`/`z`/`y`, `Arrow*`,
///   `Backspace`, `Delete`, `Home`, `End`) are kept; other `Control`/`Meta+<char>` fail closed.
/// - `Enter`, `enter`, `NumpadEnter`, `Tab`, `Escape`, arrows, F-keys are non-typing.
pub fn is_character_key(key: &str) -> bool {
    if key.chars().count() == 1 {
        return true;
    }
    let chord = playright_engine::parse_key_chord(key);
    if chord.has_unknown_modifier {
        return true;
    }
    let non_typing = is_non_typing_key(chord.key);
    if chord.has_control() && chord.has_alt() {
        return !non_typing;
    }
    if chord.has_control() || chord.has_meta() {
        if non_typing {
            return false;
        }
        let is_editing_shortcut = !chord.has_alt()
            && chord.key.len() == 1
            && matches!(
                chord.key.as_bytes()[0].to_ascii_lowercase(),
                b'a' | b'c' | b'v' | b'x' | b'z' | b'y'
            );
        return !is_editing_shortcut;
    }
    !non_typing
}

/// Up to three elements that plausibly are what `query` meant. Elements sharing nothing with
/// the query are never returned: an unrelated suggestion is worse than none.
fn compute_near_matches(elements: &[InteractiveElementRaw], query: &str) -> Vec<ElementRefSummary> {
    let (phrase, words) = near_match_terms(query);
    if phrase.is_empty() && words.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(i32, usize)> = elements
        .iter()
        .enumerate()
        .filter_map(|(i, el)| {
            let name_l = el.name.to_lowercase();
            let role_l = el.role.to_lowercase();
            let test_id_l = extract_test_id_from_css(&el.fallback_css).map(|t| t.to_lowercase());
            let mut score = 0i32;
            if !phrase.is_empty() && name_l == phrase {
                score += 40;
            } else if phrase.len() >= 2 && name_l.contains(&phrase) {
                score += 20;
            }
            if let Some(ref tid) = test_id_l {
                if !phrase.is_empty() && *tid == phrase {
                    score += 40;
                } else if phrase.len() >= 2 && (tid.contains(&phrase) || phrase.contains(tid.as_str())) {
                    score += 20;
                }
            }
            let name_words: Vec<&str> = name_l
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| !w.is_empty())
                .collect();
            let tid_words: Vec<&str> = test_id_l
                .as_deref()
                .map(|t| {
                    t.split(|c: char| !c.is_alphanumeric())
                        .filter(|w| !w.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            for w in &words {
                let long = w.chars().count() >= 4;
                // Short words ("in", "to") only count as whole words: as substrings they
                // match half the page.
                if name_words.contains(&w.as_str())
                    || (long && name_l.contains(w.as_str()))
                    || tid_words.contains(&w.as_str())
                    || (long && test_id_l.as_deref().is_some_and(|t| t.contains(w.as_str())))
                {
                    score += 6;
                } else if *w == role_l {
                    score += 2;
                } else if long {
                    // Tolerate typos / inflections: a shared 4-char stem with any name word.
                    let stem: String = w.chars().take(4).collect();
                    if name_words.iter().any(|nw| nw.starts_with(&stem))
                        || tid_words.iter().any(|tw| tw.starts_with(&stem))
                    {
                        score += 3;
                    }
                }
            }
            (score > 0).then_some((score, i))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored
        .into_iter()
        .take(3)
        .map(|(_, idx)| summary_at(elements, idx))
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
            ignore_https_errors: false,
            is_mobile: false,
            has_touch: false,
            user_agent: None,
            http_credentials: None,
            javascript_enabled: true,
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
            .capture_frame(CaptureOptions::default())
            .await
            .map_err(CodedAppError::from_engine)?;
        let encoded = tokio::task::spawn_blocking(move || {
            playright_vision::annotate_and_encode_webp_frame(&raw_frame, &[], false)
        })
        .await
        .map_err(|e| {
            CodedAppError::simple(
                ErrorCode::EngineUnavailable,
                format!("vision task failed: {e}"),
                false,
            )
        })?
        .map_err(|e| CodedAppError::simple(ErrorCode::EngineUnavailable, e.to_string(), false))?;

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

/// Base64 of `<!DOCTYPE html><html></html>`, used to fulfill synthetic origin-seeding
/// navigations without making any network requests.
const IDB_SEED_HTML_B64: &str = "PCFET0NUWVBFIGh0bWw+PGh0bWw+PC9odG1sPg==";

/// Normalize an origin string for IndexedDB seeding. Only `http://` and `https://`
/// origins without embedded credentials or control characters are permitted; default ports
/// (`:80` for `http`, `:443` for `https`) and any path/query/fragment are stripped.
pub fn normalize_http_origin(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    let (scheme, rest) = raw.split_once("://")?;
    let scheme_lc = scheme.to_ascii_lowercase();
    if scheme_lc != "http" && scheme_lc != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let norm_authority = if let Some(rest_v6) = authority.strip_prefix('[') {
        let (host, tail) = rest_v6.split_once(']')?;
        if host.is_empty() {
            return None;
        }
        let port_part = if tail.is_empty() {
            ""
        } else {
            let p = tail.strip_prefix(':')?;
            if p.is_empty() || p.parse::<u16>().is_err() {
                return None;
            }
            p
        };
        if (scheme_lc == "http" && port_part == "80")
            || (scheme_lc == "https" && port_part == "443")
            || port_part.is_empty()
        {
            format!("[{}]", host.to_ascii_lowercase())
        } else {
            format!("[{}]:{port_part}", host.to_ascii_lowercase())
        }
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        if host.is_empty() || port.is_empty() || port.parse::<u16>().is_err() {
            return None;
        }
        if (scheme_lc == "http" && port == "80") || (scheme_lc == "https" && port == "443") {
            host.to_ascii_lowercase()
        } else {
            format!("{}:{port}", host.to_ascii_lowercase())
        }
    } else {
        authority.to_ascii_lowercase()
    };
    Some(format!("{scheme_lc}://{norm_authority}"))
}

/// Populate IndexedDB databases for one or more HTTP(S) origins inside `ctx` using a
/// short-lived child page that intercepts its own document request locally.
pub async fn seed_indexeddb_origins(
    ctx: &dyn EngineContext,
    origins: &[(String, Vec<playright_protocol::IndexedDbDatabaseSpec>)],
) -> Result<(), CodedAppError> {
    let mut normalized: Vec<(String, &[playright_protocol::IndexedDbDatabaseSpec])> = Vec::new();
    for (raw_origin, dbs) in origins {
        if dbs.is_empty() {
            continue;
        }
        let origin = normalize_http_origin(raw_origin).ok_or_else(|| {
            CodedAppError::simple(
                ErrorCode::InvalidRequest,
                format!("unsupported IndexedDB storageState origin: {raw_origin}"),
                false,
            )
        })?;
        normalized.push((origin, dbs.as_slice()));
    }
    if normalized.is_empty() {
        return Ok(());
    }

    let seed_ctx = ctx
        .new_page_context()
        .await
        .map_err(CodedAppError::from_engine)?;
    let seed_res: Result<(), CodedAppError> = async {
        let seed_page: Arc<dyn EnginePage> = Arc::from(
            seed_ctx
                .primary_page()
                .await
                .map_err(CodedAppError::from_engine)?,
        );
        seed_page
            .set_fetch_patterns(vec!["*".to_string()])
            .await
            .map_err(CodedAppError::from_engine)?;

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let page_clone = Arc::clone(&seed_page);
        let stop_clone = Arc::clone(&stop);
        let interceptor_task = tokio::spawn(async move {
            let mut headers = BTreeMap::new();
            headers.insert(
                "content-type".to_string(),
                "text/html; charset=utf-8".to_string(),
            );
            while !stop_clone.load(Ordering::Acquire) {
                match page_clone.poll_route_intercept(250).await {
                    Ok(Some(req)) => {
                        let _ = page_clone
                            .resolve_route_intercept(
                                &req.intercept_id,
                                playright_protocol::RouteResolution::Fulfill {
                                    status: 200,
                                    headers: headers.clone(),
                                    body_base64: Some(IDB_SEED_HTML_B64.to_string()),
                                },
                            )
                            .await;
                    }
                    Ok(None) => {}
                    Err(_) => break,
                }
            }
        });

        let mut loop_res: Result<(), CodedAppError> = Ok(());
        for (origin, dbs) in &normalized {
            let seed_url = format!("{origin}/__playright_idb_seed__");
            if let Err(e) = seed_page.navigate(&seed_url, 10_000).await {
                loop_res = Err(CodedAppError::from_engine(e));
                break;
            }
            let restore_js =
                playright_engine::dom_js::build_restore_indexeddb_js(origin, dbs);
            match seed_page.eval_json(&restore_js, true).await {
                Ok(val) => {
                    if val.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                        let detail = val
                            .get("error")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown IndexedDB restore failure");
                        loop_res = Err(CodedAppError::simple(
                            ErrorCode::ScriptEvaluationError,
                            format!("failed to restore IndexedDB for {origin}: {detail}"),
                            false,
                        ));
                        break;
                    }
                }
                Err(e) => {
                    loop_res = Err(CodedAppError::from_engine(e));
                    break;
                }
            }
        }

        stop.store(true, Ordering::Release);
        let _ = seed_page.set_fetch_patterns(Vec::new()).await;
        interceptor_task.abort();
        let _ = interceptor_task.await;
        loop_res
    }
    .await;

    let _ = seed_ctx.dispose().await;
    seed_res
}

#[cfg(test)]
mod target_parsing_tests {
    use super::*;

    fn el(role: &str, name: &str) -> InteractiveElementRaw {
        InteractiveElementRaw {
            role: role.into(),
            name: name.into(),
            value: None,
            placeholder: None,
            disabled: false,
            checked: None,
            x: 0.0,
            y: 0.0,
            width: 10.0,
            height: 10.0,
            fallback_css: format!("#{}", name.to_lowercase().replace(' ', "-")),
            backend_node_id: None,
        }
    }

    #[test]
    fn role_target_accepts_bracket_colon_and_bare_forms() {
        let some = |r: &str, n: Option<&str>, exact: bool| Some((r.to_string(), n.map(ToString::to_string), exact));
        assert_eq!(parse_role_target(r#"button[name="Accept"]"#), some("button", Some("Accept"), false));
        assert_eq!(parse_role_target("link[name='Sign In']"), some("link", Some("Sign In"), false));
        assert_eq!(parse_role_target("button[name=Accept]"), some("button", Some("Accept"), false));
        assert_eq!(parse_role_target("button:Accept"), some("button", Some("Accept"), false));
        assert_eq!(parse_role_target("button:Save [draft]"), some("button", Some("Save [draft]"), false));
        assert_eq!(parse_role_target("Button"), some("button", None, false));
        assert_eq!(parse_role_target(r#"button[name="Accept"][exact]"#), some("button", Some("Accept"), true));
        assert_eq!(parse_role_target("button[name=Accept][exact=true]"), some("button", Some("Accept"), true));
        assert_eq!(parse_role_target("button[name=Accept][exact=false]"), some("button", Some("Accept"), false));
        // Brackets and colons inside a quoted name are part of the name.
        assert_eq!(parse_role_target(r#"button[name="Save [draft]: now"]"#), some("button", Some("Save [draft]: now"), false));
    }

    #[test]
    fn role_target_rejects_malformed_specs() {
        for bad in ["", "button[name=", "button[bogus=1]", "button[name=A]trailing", "but ton[name=A]"] {
            assert_eq!(parse_role_target(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn target_descriptor_routes_role_text_and_css() {
        let paths = RuntimePaths::from_root(std::env::temp_dir().join("pr-unit-no-io"));
        let mut entry = SessionEntry::new("t".into(), &paths, ViewportConfig::default());

        let p = parse_target_descriptor(&mut entry, r#"role=button[name="Accept"]"#).unwrap();
        assert_eq!(p.role_name, Some(("button".into(), "Accept".into())));
        assert!(p.fallback_css.is_none(), "a role target must never reach querySelector");
        let p = parse_target_descriptor(&mut entry, "role=link[name='Sign In']").unwrap();
        assert_eq!(p.role_name, Some(("link".into(), "Sign In".into())));
        let p = parse_target_descriptor(&mut entry, "role=button[name=Accept]").unwrap();
        assert_eq!(p.role_name, Some(("button".into(), "Accept".into())));
        let p = parse_target_descriptor(&mut entry, "role=button:Accept").unwrap();
        assert_eq!(p.role_name, Some(("button".into(), "Accept".into())));
        let p = parse_target_descriptor(&mut entry, "role=button[name=Accept][exact]").unwrap();
        assert_eq!(p.role_name, Some(("button[exact]".into(), "Accept".into())));
        let p = parse_target_descriptor(&mut entry, "role=button").unwrap();
        assert_eq!(p.role_name, Some(("button".into(), String::new())));

        let p = parse_target_descriptor(&mut entry, "text=Sign In").unwrap();
        assert_eq!(p.text_query.as_deref(), Some("Sign In"));
        let p = parse_target_descriptor(&mut entry, r#"text="Sign In""#).unwrap();
        assert_eq!(p.text_query.as_deref(), Some("Sign In"));
        let p = parse_target_descriptor(&mut entry, "text='Sign In'").unwrap();
        assert_eq!(p.text_query.as_deref(), Some("Sign In"));

        let p = parse_target_descriptor(&mut entry, "#submit").unwrap();
        assert_eq!(p.fallback_css.as_deref(), Some("#submit"));

        let err = parse_target_descriptor(&mut entry, "role=button[name=").err().unwrap();
        assert_eq!(err.code, ErrorCode::InvalidRequest);
    }

    #[test]
    fn near_matches_understand_every_target_syntax_and_skip_unrelated() {
        let els = vec![el("link", "Pricing"), el("button", "Accept"), el("link", "Sign In"), el("textbox", "Email")];
        let names = |q: &str| -> Vec<String> {
            compute_near_matches(&els, q).into_iter().map(|m| m.name).collect()
        };
        assert_eq!(names("text=Accept"), ["Accept"]);
        assert_eq!(names(r#"role=button[name="Accept"]"#), ["Accept"]);
        assert_eq!(names("role=link:Sign In"), ["Sign In", "Pricing"]);
        assert_eq!(names("text=Acceptt"), ["Accept"]);
        assert_eq!(names("text=sign in now"), ["Sign In"]);
        assert_eq!(names("#email-input"), ["Email"]);
        assert!(names("text=Checkout").is_empty());
        assert!(names("@70").is_empty());
        assert_eq!(compute_near_matches(&els, "text=Accept")[0].ref_id, 2);
    }

    #[test]
    fn stale_ref_names_the_cause_and_the_new_ref() {
        let paths = RuntimePaths::from_root(std::env::temp_dir().join("pr-unit-no-io"));
        let mut entry = SessionEntry::new("t".into(), &paths, ViewportConfig::default());
        let target = |id: u32, role: &str, name: &str| RefTarget {
            ref_id: id,
            backend_node_id: None,
            role: role.into(),
            name: name.into(),
            fallback_css: format!("#{name}"),
            last_center: (0.0, 0.0),
        };
        entry.prev_ref_map.insert(2, target(2, "button", "Accept"));
        entry.ref_map.insert(1, target(1, "link", "Pricing"));
        entry.ref_map.insert(2, target(2, "link", "Pricing 2"));
        entry.ref_map.insert(3, target(3, "button", "Accept"));
        entry.last_elements = vec![el("link", "Pricing"), el("link", "Pricing 2"), el("button", "Accept")];
        entry.last_ref_reason = Some("batch step #1 failure snap".into());
        entry.refs_unseen = true;

        // `@2` exists but silently became a different control: refuse and point at `@3`.
        let err = parse_target_descriptor(&mut entry, "@2").err().unwrap();
        assert_eq!(err.code, ErrorCode::StaleRef);
        assert_eq!(
            err.message,
            "unknown ref '@2' (refs rebuilt by: batch step #1 failure snap; previously [button] \"Accept\" — now @3)"
        );
        assert_eq!(err.details.as_ref().unwrap().near_matches.as_ref().unwrap()[0].ref_id, 3);
        // A retry of the same stale ref is refused again; only the ref the diagnostic named
        // is trusted.
        assert!(entry.refs_unseen);
        assert_eq!(parse_target_descriptor(&mut entry, "@2").err().unwrap().code, ErrorCode::StaleRef);
        entry.prev_ref_map.insert(3, target(3, "link", "Old Third"));
        assert!(parse_target_descriptor(&mut entry, "@3").is_ok());
        // Inside a batch that navigated explicitly, the new page's refs are addressed on purpose.
        entry.batch_explicit_nav = true;
        assert!(parse_target_descriptor(&mut entry, "@2").is_ok());
        entry.batch_explicit_nav = false;

        let err = parse_target_descriptor(&mut entry, "@70").err().unwrap();
        assert!(err.message.contains("3 visible refs now available"), "{}", err.message);
    }

    #[test]
    fn consecutive_unseen_rebuilds_keep_the_table_the_caller_saw() {
        let paths = RuntimePaths::from_root(std::env::temp_dir().join("pr-unit-no-io"));
        let mut entry = SessionEntry::new("t".into(), &paths, ViewportConfig::default());
        let target = |id: u32, name: &str| RefTarget {
            ref_id: id,
            backend_node_id: None,
            role: "button".into(),
            name: name.into(),
            fallback_css: format!("#{name}"),
            last_center: (0.0, 0.0),
        };
        // The caller received this table (a `snap`).
        entry.ref_map.insert(1, target(1, "Accept"));
        entry.refs_unseen = false;

        // First silent rebuild: the seen table becomes the reference.
        entry.begin_ref_rebuild("settle after click");
        assert_eq!(entry.prev_ref_map[&1].name, "Accept");
        entry.ref_map.insert(1, target(1, "Intermediate"));

        // Second silent rebuild: the intermediate table was never shown, so it must not
        // replace what the caller knows.
        entry.begin_ref_rebuild("batch step #2 failure snap");
        assert_eq!(entry.prev_ref_map[&1].name, "Accept");
        entry.ref_map.insert(1, target(1, "Decline"));
        entry.ref_map.insert(2, target(2, "Accept"));
        entry.last_elements = vec![el("button", "Decline"), el("button", "Accept")];

        let err = parse_target_descriptor(&mut entry, "@1").err().unwrap();
        assert_eq!(err.code, ErrorCode::StaleRef);
        assert!(err.message.contains("previously [button] \"Accept\" — now @2"), "{}", err.message);
        assert_eq!(entry.last_ref_generation, 2);
    }

    #[test]
    fn post_open_redirect_refuses_unique_namesake_from_pre_batch_page() {
        let paths = RuntimePaths::from_root(std::env::temp_dir().join("pr-unit-no-io"));
        let mut entry = SessionEntry::new("t".into(), &paths, ViewportConfig::default());
        let target = |id: u32, bnid: Option<i64>, name: &str| RefTarget {
            ref_id: id,
            backend_node_id: bnid,
            role: "button".into(),
            name: name.into(),
            fallback_css: format!("#{name}"),
            last_center: (0.0, 0.0),
        };

        // Pre-batch page `/origin`: caller saw `@1` = unique [button] "Confirm".
        entry.url = "http://localhost/origin".into();
        entry.ref_map.insert(1, target(1, Some(10), "Confirm"));
        entry.refs_unseen = false;
        entry.seen_ref_url = Some(entry.url.clone());

        // Step 0 (`open /gate`): rebuilds refs and invalidates pre-batch `prev_ref_url`.
        entry.url = "http://localhost/gate".into();
        entry.begin_ref_rebuild("open http://localhost/gate");
        entry.prev_ref_url = None;
        entry.ref_map.insert(1, target(1, Some(20), "Proceed"));
        entry.batch_explicit_nav = true;

        // Unrequested client-side redirect to `/landing` (or back to `/origin`) before step 1:
        for landing_url in ["http://localhost/landing", "http://localhost/origin"] {
            entry.url = landing_url.into();
            entry.begin_ref_rebuild(&format!("batch step #1: page changed to {landing_url}"));
            entry.prev_ref_url = None;
            entry.batch_explicit_nav = false;
            entry.ref_map.insert(1, target(1, Some(99), "Confirm"));
            entry.last_elements = vec![el("button", "Confirm")];

            let err = parse_target_descriptor(&mut entry, "@1").err().unwrap();
            assert_eq!(err.code, ErrorCode::StaleRef, "landing_url={landing_url}");
        }
    }

    #[test]
    fn rebound_refs_recover_by_stable_css_or_anchor_and_refuse_positional() {
        let paths = RuntimePaths::from_root(std::env::temp_dir().join("pr-unit-no-io"));
        let mut entry = SessionEntry::new("t".into(), &paths, ViewportConfig::default());
        let rt = |id: u32, role: &str, name: &str, css: &str| RefTarget {
            ref_id: id,
            backend_node_id: None,
            role: role.into(),
            name: name.into(),
            fallback_css: css.into(),
            last_center: (0.0, 0.0),
        };
        entry.refs_rebound = true;
        // 1: unique named positional button -> [bound]
        entry.ref_map.insert(1, rt(1, "button", "Save all", "body > button:nth-of-type(1)"));
        // 2: unnamed input with stable [name] -> [bound-css]
        entry.ref_map.insert(2, rt(2, "textbox", "", r#"input[name="email"]"#));
        // 3: unnamed positional button -> STALE_REF
        entry.ref_map.insert(3, rt(3, "button", "", "body > div:nth-of-type(3) > button"));
        // 4, 5: namesake "Delete" buttons inside distinct stable containers (non-positional) -> [bound-css]
        entry.ref_map.insert(4, rt(4, "button", "Delete", "#row-1 button"));
        entry.ref_map.insert(5, rt(5, "button", "Delete", "#row-2 button"));
        // 6, 7: namesake "Edit" buttons with positional path inside distinct stable anchors -> [bound-anchor]
        entry.ref_map.insert(6, rt(6, "button", "Edit", "#row-1 > button:nth-of-type(1)"));
        entry.ref_map.insert(7, rt(7, "button", "Edit", "#row-2 > button:nth-of-type(1)"));
        // 8, 9: namesake "Copy" buttons inside the SAME anchor -> STALE_REF
        entry.ref_map.insert(8, rt(8, "button", "Copy", "#row-1 > button:nth-of-type(2)"));
        entry.ref_map.insert(9, rt(9, "button", "Copy", "#row-1 > button:nth-of-type(3)"));
        // 10, 11: namesake "Remove" buttons with no stable anchor -> STALE_REF
        entry.ref_map.insert(10, rt(10, "button", "Remove", "body > div:nth-of-type(1) > button"));
        entry.ref_map.insert(11, rt(11, "button", "Remove", "body > div:nth-of-type(2) > button"));

        let p1 = parse_target_descriptor(&mut entry, "@1").unwrap();
        assert_eq!(p1.role_name, Some(("button[bound]".into(), "Save all".into())));

        let p2 = parse_target_descriptor(&mut entry, "@2").unwrap();
        assert_eq!(p2.role_name, Some(("textbox[bound-css]".into(), String::new())));

        assert_eq!(parse_target_descriptor(&mut entry, "@3").err().unwrap().code, ErrorCode::StaleRef);

        let p5 = parse_target_descriptor(&mut entry, "@5").unwrap();
        assert_eq!(p5.role_name, Some(("button[bound-css]".into(), "Delete".into())));

        let p7 = parse_target_descriptor(&mut entry, "@7").unwrap();
        assert_eq!(p7.role_name, Some(("button[bound-anchor]".into(), "Edit".into())));
        assert_eq!(p7.fallback_css.as_deref(), Some("#row-2 > button:nth-of-type(1)"));

        assert_eq!(parse_target_descriptor(&mut entry, "@8").err().unwrap().code, ErrorCode::StaleRef);
        assert_eq!(parse_target_descriptor(&mut entry, "@10").err().unwrap().code, ErrorCode::StaleRef);

        // Live (non-rebound) refs carry [rebind-css] / [rebind-anchor] hints for reload safety.
        entry.refs_rebound = false;
        entry.ref_map.get_mut(&2).unwrap().backend_node_id = Some(102);
        entry.ref_map.get_mut(&3).unwrap().backend_node_id = Some(103);
        let live2 = parse_target_descriptor(&mut entry, "@2").unwrap();
        assert_eq!(live2.role_name, Some(("textbox[rebind-css]".into(), String::new())));
        let live3 = parse_target_descriptor(&mut entry, "@3").unwrap();
        assert_eq!(live3.role_name, Some(("button[rebind-css]".into(), String::new())));
        let live7 = parse_target_descriptor(&mut entry, "@7").unwrap();
        assert_eq!(live7.role_name, Some(("button[rebind-anchor]".into(), "Edit".into())));
    }

    #[test]
    fn is_character_key_classifies_chords_and_fails_closed() {
        for key in [
            "a",
            "1",
            "+",
            "Shift+A",
            "ShiftLeft+a",
            "ShiftRight+z",
            "Shift++",
            "Alt+3",
            "AltLeft+3",
            "AltRight+e",
            "Option+3",
            "AltGr+e",
            "AltGraph+2",
            "Foo+3",
            "Control+Alt+2",
            "Control+Alt+q",
            "Control+q",
            "Meta+1",
            "ControlOrMeta+k",
            "Numpad4",
            "IntlBackslash",
            "SomeUnknownKey",
        ] {
            assert!(is_character_key(key), "expected {key:?} to count as typing");
        }
        for key in [
            "Enter",
            "enter",
            "NumpadEnter",
            "numpadenter",
            "Tab",
            "Escape",
            "Esc",
            "Backspace",
            "Delete",
            "Home",
            "End",
            "PageUp",
            "PageDown",
            "ArrowLeft",
            "ArrowRight",
            "ArrowUp",
            "ArrowDown",
            "F1",
            "F12",
            "f5",
            "Control+a",
            "Control+A",
            "Meta+v",
            "ControlOrMeta+c",
            "Control+Shift+z",
            "Meta+x",
            "Control+y",
            "Control+ArrowLeft",
            "Control+Backspace",
            "Control+Alt+Delete",
        ] {
            assert!(!is_character_key(key), "expected {key:?} to be non-typing");
        }
    }
}

#[cfg(test)]
mod engine_recovery_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn state(tag: &str) -> DaemonState {
        let root = std::env::temp_dir().join(format!(
            "pr-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = RuntimePaths::from_root(root);
        paths.ensure_dirs().unwrap();
        DaemonState::new(paths, PlayRightConfig::default())
    }

    fn launch_dirs(state: &DaemonState) -> usize {
        std::fs::read_dir(&state.paths.chrome_profile_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("pr-"))
            .count()
    }

    async fn cleanup(state: &DaemonState) {
        if let Some(eng) = state.chromium_engine.write().await.take() {
            let _ = eng.shutdown().await;
        }
        let _ = std::fs::remove_dir_all(&state.paths.runtime_dir);
    }

    // R-PR-12b: (Detects the regression on macOS only, where health_check measures memory
    // through `ps`; on Linux it reads /proc, which this fake `ps` does not see.)
    static ENV_PATH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct PathGuard(std::ffi::OsString);
    impl Drop for PathGuard {
        fn drop(&mut self) {
            // SAFETY: serialized via `ENV_PATH_LOCK`.
            unsafe { std::env::set_var("PATH", &self.0) };
        }
    }

    // The per-command liveness check must not run `ps` (health_check measures
    // the process tree's memory through it, while holding the engine lock).
    #[tokio::test]
    async fn hot_path_liveness_check_spawns_no_process() {
        let st = state("alive");
        st.ensure_chromium_engine().await.unwrap();
        assert!(st.engine_is_alive(EngineKind::Chromium).await);

        let bin = st.paths.runtime_dir.join("fake-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let counter = st.paths.runtime_dir.join("ps-calls");
        let fake = bin.join("ps");
        std::fs::write(
            &fake,
            format!("#!/bin/sh\necho x >> '{}'\nexec /bin/ps \"$@\"\n", counter.display()),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let calls = {
            let _env_guard = ENV_PATH_LOCK.lock().await;
            let old_path = std::env::var_os("PATH").unwrap_or_default();
            let _restore = PathGuard(old_path.clone());
            let mut path = std::ffi::OsString::from(&bin);
            path.push(":");
            path.push(&old_path);
            // SAFETY: serialized by `ENV_PATH_LOCK` and restored on drop.
            unsafe { std::env::set_var("PATH", &path) };
            for _ in 0..5 {
                assert!(st.engine_is_alive(EngineKind::Chromium).await);
            }
            std::fs::read_to_string(&counter).map(|c| c.lines().count()).unwrap_or(0)
        };
        cleanup(&st).await;
        assert_eq!(calls, 0, "the hot-path liveness check spawned `ps`");
    }

    #[tokio::test]
    async fn liveness_check_notices_a_killed_engine() {
        let st = state("killed");
        let eng = st.ensure_chromium_engine().await.unwrap();
        let pid = eng.browser_pid().unwrap();
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        let mut dead = false;
        for _ in 0..100 {
            if !st.engine_is_alive(EngineKind::Chromium).await {
                dead = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        drop(eng);
        cleanup(&st).await;
        assert!(dead, "a SIGKILLed engine must read as not alive");
    }

    // R-PR-6: a forced restart must discard the old browser profile like a normal one.
    #[tokio::test]
    async fn forced_restart_discards_the_old_profile() {
        let st = state("force");
        st.ensure_chromium_engine().await.unwrap();
        let old = st.chromium_profile_dir.lock().await.clone().unwrap();
        assert!(old.exists());
        let epoch = st.engine_epoch_for(EngineKind::Chromium);
        st.force_restart_engine(EngineKind::Chromium, epoch).await;
        assert!(!old.exists(), "old profile leaked after a forced restart");
        assert!(st.chromium_profile_dir.lock().await.is_none());
        st.ensure_chromium_engine().await.unwrap();
        assert_eq!(launch_dirs(&st), 1);
        cleanup(&st).await;
    }

    // R-PR-7: the epoch is read in the same lock acquisition as the engine, so it always
    // names the engine returned (a restart in between used to pair the new epoch with the old
    // engine, or the reverse).
    // R-daemon-1: a popup belongs to the epoch of the context that opened it, even if the
    // engine epoch moved on before the child was installed.
    #[tokio::test]
    async fn popup_keeps_the_epoch_of_its_parent_context() {
        let st = state("popup");
        let arc = st.get_or_create_session("p").await;
        let parent_epoch = {
            let mut entry = arc.lock().await;
            st.ensure_session_hot(&mut entry, None, None, None, false).await.unwrap();
            entry.live.as_ref().unwrap().engine_epoch
        };
        st.chromium_epoch.fetch_add(1, Ordering::AcqRel);
        let (eng, _) = st.ensure_engine_with_epoch(EngineKind::Chromium).await.unwrap();
        let ctx = eng
            .claim_context(ContextOptions {
                viewport: ViewportConfig::default(),
                extra_headers: BTreeMap::new(),
                ignore_https_errors: false,
                is_mobile: false,
                has_touch: false,
                user_agent: None,
                http_credentials: None,
                javascript_enabled: true,
            })
            .await
            .unwrap();
        let child = st
            .install_child_context("p", EngineKind::Chromium, ViewportConfig::default(), None, ctx)
            .await
            .unwrap();
        let child_arc = st.get_or_create_session(&child).await;
        let child_epoch = child_arc.lock().await.live.as_ref().unwrap().engine_epoch;
        cleanup(&st).await;
        assert_eq!(child_epoch, parent_epoch);
    }

    #[tokio::test]
    async fn engine_comes_with_its_own_epoch() {
        let st = state("epoch");
        let (_, first) = st.ensure_engine_with_epoch(EngineKind::Chromium).await.unwrap();
        assert_eq!(first, st.engine_epoch_for(EngineKind::Chromium));
        st.force_restart_engine(EngineKind::Chromium, first).await;
        let (_, second) = st.ensure_engine_with_epoch(EngineKind::Chromium).await.unwrap();
        assert_eq!(second, first + 1);
        cleanup(&st).await;
    }

    #[tokio::test]
    async fn lease_session_ids_are_random_unguessable_hex() {
        let st = state("lease-ids");
        let mut seen = std::collections::HashSet::new();
        for _ in 0..32 {
            let sid = st.allocate_lease_session_id().await.unwrap();
            assert!(playright_protocol::validate_session_id(&sid).is_ok(), "invalid sid: {sid}");
            let suffix = sid.strip_prefix("test-").expect("must start with test-");
            assert_eq!(suffix.len(), 32, "expected 32 hex chars, got {sid}");
            assert!(
                suffix.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                "expected lowercase hex suffix, got {sid}"
            );
            assert!(seen.insert(sid), "duplicate lease session id generated");
        }
        cleanup(&st).await;
    }

    #[tokio::test]
    async fn lease_access_enforces_owner_pid_and_close_all_preserves_other_leases() {
        let st = state("lease-acl");

        // Regular (unleased) session named test-manual: any PID allowed.
        let manual = st.get_or_create_session("test-manual").await;
        manual.lock().await.sync_meta();
        assert!(st.check_lease_access("test-manual", Some(1111)).await.is_ok());
        assert!(st.check_lease_access("test-manual", Some(2222)).await.is_ok());
        assert!(st.check_lease_access("test-manual", None).await.is_ok());

        // Leased session owned by PID 1111.
        let leased_sid = st.allocate_lease_session_id().await.unwrap();
        let leased = st.get_or_create_session(&leased_sid).await;
        {
            let mut entry = leased.lock().await;
            entry.pinned = true;
            entry.lease_owner_pid = Some(1111);
            entry.sync_meta();
        }
        assert!(st.check_lease_access(&leased_sid, Some(1111)).await.is_ok());
        let err_other = st.check_lease_access(&leased_sid, Some(2222)).await.unwrap_err();
        assert_eq!(err_other.code, ErrorCode::InvalidRequest);
        assert!(err_other.message.contains("leased by another process"));
        let err_none = st.check_lease_access(&leased_sid, None).await.unwrap_err();
        assert_eq!(err_none.code, ErrorCode::InvalidRequest);

        // close_all_sessions from PID 2222 closes unleased sessions but leaves PID 1111's lease intact.
        let closed = st.close_all_sessions(Some(2222)).await;
        assert_eq!(closed, 1);
        assert!(st.get_fast_session("test-manual").await.is_none());
        assert!(st.get_fast_session(&leased_sid).await.is_some());

        // close_all_sessions from PID 1111 closes its own leased session.
        let closed_own = st.close_all_sessions(Some(1111)).await;
        assert_eq!(closed_own, 1);
        assert!(st.get_fast_session(&leased_sid).await.is_none());

        cleanup(&st).await;
    }

    #[test]
    fn normalize_http_origin_validates_and_normalizes() {
        assert_eq!(
            normalize_http_origin("http://127.0.0.1:8080/app?x=1#h"),
            Some("http://127.0.0.1:8080".to_string())
        );
        assert_eq!(
            normalize_http_origin("HTTPS://Example.COM:443/"),
            Some("https://example.com".to_string())
        );
        assert_eq!(
            normalize_http_origin("http://localhost:80"),
            Some("http://localhost".to_string())
        );
        assert_eq!(
            normalize_http_origin("http://[::1]:3000/path"),
            Some("http://[::1]:3000".to_string())
        );
        assert_eq!(normalize_http_origin("javascript:alert(1)"), None);
        assert_eq!(normalize_http_origin("file:///etc/passwd"), None);
        assert_eq!(normalize_http_origin("https://user:pass@example.com"), None);
        assert_eq!(normalize_http_origin("http://example.com:notaport"), None);
        assert_eq!(normalize_http_origin("http://example.com\n"), None);
    }
}
