//! `EnginePage` implementation, provisional target state machine, isolated utility world,
//! frames, dialogs, file choosers, exposed bindings, screenshots, screencast, and JS handles
//! for Playwright's patched Linux WebKit (`--inspector-pipe`).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::Engine as _;
use playright_engine::dom_js::{
    build_extract_interactive_stub_js, build_resolve_selector_js, build_resolve_selector_stub_js,
    dom_helpers_install_js, CHECK_ACTIONABILITY_FN_JS, CHECK_ACTIONABILITY_STUB_FN_JS,
    FULL_PAGE_PRESCROLL_JS, MAIN_WORLD_SECRET_TRACK_JS, PLAYRIGHT_WORLD_BOOTSTRAP_JS,
    SECRET_FIELD_FN_JS, SELECT_OPTIONS_FN_JS, SETTLE_PROBE_JS,
};
use playright_engine::locator_js::{
    build_assert_locator_js, build_query_chain_all_js, build_query_chain_first_js,
    build_query_locator_js, build_query_selector_js, build_query_selector_on_this_fn,
    build_resolve_strict_locator_js, extract_resilient_selector_fn_js,
    EXTRACT_RESILIENT_SELECTOR_STUB_FN_JS, LOCATOR_RUNTIME_INSTALL_JS, LOCATOR_RUNTIME_SENTINEL,
};
use playright_engine::{
    parse_key_chord, parse_png_dimensions, resolve_modifiers, shared as engine_shared,
    ActionPointResult, AssertionOutcome, CachedPatternMatcher, CaptureOptions, CapturedFrame,
    EngineError, EnginePage, EngineRawEvent, GlobSetMatcher, HitGuard, HitTarget,
    InteractiveElementRaw, LifecycleState, LocatorMode, MediaEmulationState, NavigationOutcome,
    NavigationSignal, NavigationSignals, ScreencastFrame, SettleStateSnapshot,
    BLOCK_SERVICE_WORKERS_INIT_SCRIPT, HIT_GUARD_INSTALL_JS, HIT_GUARD_STOP_BUDGET,
    HIT_GUARD_STOP_JS,
};
use playright_protocol::{
    validate_extra_headers, validate_referer_header, ConsoleArg, ConsoleLocation, ErrorCode,
    ExposedBindingCallPayload, FileChooserPayloadFile, FrameInfo, HandleArg, HandlePropertyEntry,
    InterceptedDialogPayload, InterceptedFileChooserPayload, InterceptedRequestPayload,
    LocatorAssertionKind, LocatorChain, LocatorQueryKind, MouseButton, PageAssertionKind,
    RemoteHandleDescriptor, RouteResolution, SelectOptionSpec, TelemetryEventKind, ViewportConfig,
    WorkerTargetInfo,
};
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, Mutex, Notify, Semaphore};
use tokio::task::JoinHandle;
use tracing::debug;

use super::context::{
    build_auth_credentials_params, http_credentials_needs_origin_interception,
    origin_scoped_always_auth_header_for, ContextShared,
};
use super::input::{
    cdp_mods_to_wk_mods, map_wk_key_descriptor, wk_modifier_bit_for_token, wk_mouse_button_bit,
    wk_mouse_button_str, WkInputState,
};
use super::network::{
    apply_interception_state, build_request_failed_event, build_request_started_event,
    build_response_telemetry_event, decode_wk_post_data, next_redirect_hop, parse_wk_headers,
    resolve_wk_intercept, validate_route_resolution, PendingIntercept, TrackedRequest,
    WkNetworkState,
};
use super::transport::{WkConnection, WkEvent};
use super::workers::{eval_in_wk_worker, initialize_worker_async, WkWorkersState};

const UTILITY_WORLD_NAME: &str = "__playright_utility_world__";
const WK_INTERNAL_BINDING_NAME: &str = "__playright_binding";
const MAX_TRACKED_HANDLES: usize = 2048;
const MAX_QUEUED_EVENTS: usize = 2048;
const MAX_CONCURRENT_FILE_CHOOSER_PROBES: usize = 32;
const MAX_LINUX_SCREENSHOT_DIM: f64 = 32767.0;
const MAX_RESPONSE_BODY_BYTES: usize = 8 * 1024 * 1024;

fn canonicalize_regular_input_files(files: Vec<PathBuf>) -> Result<Vec<String>, EngineError> {
    let mut paths = Vec::with_capacity(files.len());
    for path in files {
        let canonical = std::fs::canonicalize(&path).map_err(|e| {
            EngineError::coded(
                ErrorCode::InvalidRequest,
                format!("invalid input file '{}': {e}", path.display()),
                false,
            )
        })?;
        let meta = std::fs::metadata(&canonical).map_err(|e| {
            EngineError::coded(
                ErrorCode::InvalidRequest,
                format!("failed to stat input file '{}': {e}", canonical.display()),
                false,
            )
        })?;
        if !meta.is_file() {
            return Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                format!("input path '{}' is not a regular file", canonical.display()),
                false,
            ));
        }
        paths.push(canonical.to_string_lossy().to_string());
    }
    Ok(paths)
}

fn build_continue_headers_with_auth(
    raw_headers: &Value,
    auth_value: &str,
) -> Option<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    if let Some(obj) = raw_headers.as_object() {
        for (k, v) in obj {
            if k.eq_ignore_ascii_case("authorization") {
                return None;
            }
            let val = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            map.insert(k.clone(), val);
        }
    }
    map.insert("Authorization".to_string(), auth_value.to_string());
    Some(map)
}

/// Locale, timezone, and Web Worker emulation page script; `__PR_LOCALE__` / `__PR_TZ__` are filled in.
const EMULATION_SHIM_JS: &str = include_str!("../emulation_shim.js");

/// Fills `__PR_LOCALE__` / `__PR_TZ__` in one pass over the template, so a value that happens to
/// contain the other placeholder is never substituted again.
fn fill_emulation_shim(template: &str, locale: Option<&str>, timezone_id: Option<&str>) -> String {
    let js = |v: Option<&str>| serde_json::to_string(&v).unwrap_or_else(|_| "null".into());
    let (loc, tz) = (js(locale), js(timezone_id));
    let mut out = String::with_capacity(template.len() + loc.len() + tz.len());
    let mut rest = template;
    while let Some(i) = rest.find("__PR_") {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        if let Some(t) = tail.strip_prefix("__PR_LOCALE__") {
            out.push_str(&loc);
            rest = t;
        } else if let Some(t) = tail.strip_prefix("__PR_TZ__") {
            out.push_str(&tz);
            rest = t;
        } else {
            out.push_str("__PR_");
            rest = &tail["__PR_".len()..];
        }
    }
    out.push_str(rest);
    out
}

fn nav_timeout_duration(timeout_ms: u64) -> Duration {
    if timeout_ms == 0 {
        Duration::from_secs(3600)
    } else {
        Duration::from_millis(timeout_ms)
    }
}

fn base64_decoded_len(s: &str) -> usize {
    let trimmed = s.trim_end_matches(|c: char| c.is_ascii_whitespace());
    let len = trimmed.len();
    if len == 0 {
        return 0;
    }
    let padding = trimmed.bytes().rev().take(2).filter(|&b| b == b'=').count();
    (len.saturating_mul(3) / 4).saturating_sub(padding)
}

fn context_still_present(st: &PageInnerState, target_id: &str, context_id: i64) -> bool {
    let Some(ctxs) = st.contexts_by_target.get(target_id) else {
        return false;
    };
    ctxs.main_by_frame.values().any(|&id| id == context_id)
        || ctxs.utility_by_frame.values().any(|&id| id == context_id)
}

static WK_SETTLE_GLOB_CACHE: CachedPatternMatcher<Arc<GlobSetMatcher>> = CachedPatternMatcher::new();
static WK_SEQ_GEN: AtomicU64 = AtomicU64::new(1);

fn next_id(prefix: &str) -> String {
    let n = WK_SEQ_GEN.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{n}")
}

fn build_ignore_globset(patterns: &[String]) -> Arc<GlobSetMatcher> {
    Arc::new(GlobSetMatcher::from_patterns_lossy(patterns))
}

fn playright_world_self_heal_js() -> &'static str {
    static JS: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!(
            "{PLAYRIGHT_WORLD_BOOTSTRAP_JS}\n;\n{}\n;\n{LOCATOR_RUNTIME_INSTALL_JS}",
            dom_helpers_install_js()
        )
    });
    JS.as_str()
}

fn wk_expose_binding_wrapper_js(name: &str) -> String {
    let name_json = serde_json::to_string(name).unwrap_or_else(|_| "\"\"".to_string());
    let internal_json = serde_json::to_string(WK_INTERNAL_BINDING_NAME)
        .unwrap_or_else(|_| "\"__playright_binding\"".to_string());
    format!(
        r#"(() => {{
  const __name = {name_json};
  const __internal = {internal_json};
  if (!globalThis.__playright_binding_state) {{
    Object.defineProperty(globalThis, '__playright_binding_state', {{
      value: {{ seq: 0, callbacks: new Map() }},
      configurable: true,
      enumerable: false,
      writable: false,
    }});
  }}
  if (!globalThis.__playright_binding_resolve) {{
    Object.defineProperty(globalThis, '__playright_binding_resolve', {{
      value: function(seq, hasResult, result, error, stack) {{
        const st = globalThis.__playright_binding_state;
        if (!st) return;
        const cb = st.callbacks.get(seq);
        if (!cb) return;
        st.callbacks.delete(seq);
        if (error !== null && error !== undefined) {{
          const err = new Error(String(error));
          if (stack) err.stack = String(stack);
          cb.reject(err);
        }} else {{
          cb.resolve(hasResult ? result : undefined);
        }}
      }},
      configurable: true,
      enumerable: false,
      writable: false,
    }});
  }}
  const __encodeArg = (v) => (v === undefined ? {{ __pr_undef: true }} : v);
  globalThis[__name] = function(...args) {{
    const st = globalThis.__playright_binding_state;
    const seq = ++st.seq;
    let payload;
    try {{
      payload = JSON.stringify({{
        name: __name,
        seq,
        args: args.map(__encodeArg),
        isMainFrame: window === window.top,
        frameUrl: String(window.location ? window.location.href : ''),
        frameName: String(window.name || ''),
      }});
    }} catch (e) {{
      return Promise.reject(e instanceof Error ? e : new Error(String(e)));
    }}
    const nativeBinding = globalThis[__internal];
    if (typeof nativeBinding !== 'function') {{
      return Promise.reject(new Error('PlayRight WebKit binding bridge unavailable'));
    }}
    return new Promise((resolve, reject) => {{
      st.callbacks.set(seq, {{ resolve, reject }});
      try {{
        nativeBinding(payload);
      }} catch (e) {{
        st.callbacks.delete(seq);
        reject(e instanceof Error ? e : new Error(String(e)));
      }}
    }});
  }};
}})()"#
    )
}

/// Resolves `(window.__pr_loc_target, css)` across light DOM, open shadow roots, and same-origin
/// iframes inside the utility world.
const WK_RESOLVE_TARGET_EL_JS: &str = r#"const deepQuery = (sel, root = document) => {
    if (!sel) return null;
    try {
      const direct = root.querySelector(sel);
      if (direct) return direct;
    } catch (_) {
      return null;
    }
    const base = root === document ? document.documentElement : root;
    if (!base || !base.querySelectorAll) return null;
    for (const n of base.querySelectorAll('*')) {
      if (n.shadowRoot) {
        const hit = deepQuery(sel, n.shadowRoot);
        if (hit) return hit;
      }
      if (n.tagName === 'IFRAME' || n.tagName === 'FRAME') {
        try {
          if (n.contentDocument) {
            const hit = deepQuery(sel, n.contentDocument);
            if (hit) return hit;
          }
        } catch (_) {}
      }
    }
    return null;
  };
  const deepActive = () => {
    let a = document.activeElement;
    for (let i = 0; i < 12 && a; i++) {
      if (a.shadowRoot && a.shadowRoot.activeElement) { a = a.shadowRoot.activeElement; continue; }
      if (a.tagName === 'IFRAME' || a.tagName === 'FRAME') {
        try {
          if (a.contentDocument && a.contentDocument.activeElement) {
            a = a.contentDocument.activeElement;
            continue;
          }
        } catch (_) {}
      }
      break;
    }
    return a;
  };
  const locEl = (window.__pr_loc_target && window.__pr_loc_target.isConnected) ? window.__pr_loc_target : null;
  const locNonTop = locEl && ((locEl.getRootNode && locEl.getRootNode() !== document) || locEl.ownerDocument !== document);
  const el = (locEl && (!css || locNonTop || locEl.matches?.(css)))
    ? locEl
    : (deepQuery(css) || locEl);"#;

#[derive(Debug, Clone)]
struct TrackedFrame {
    frame_id: String,
    parent_frame_id: Option<String>,
    name: String,
    url: String,
    dom_content_loaded: bool,
    loaded: bool,
    same_document: bool,
    nav_seq: u64,
}

#[derive(Default)]
struct TargetContexts {
    main_by_frame: HashMap<String, i64>,
    utility_by_frame: HashMap<String, i64>,
    bootstrapped_utility: HashSet<i64>,
}

#[derive(Debug, Clone)]
struct TrackedHandle {
    target_id: String,
    frame_id: Option<String>,
}

#[derive(Default)]
struct HandleRegistry {
    handles: HashMap<String, TrackedHandle>,
    order: VecDeque<String>,
}

struct PendingDialog {
    dialog_type: String,
}

struct PendingFileChooser {
    target_id: String,
    object_id: String,
}

struct PendingBindingCall {
    target_id: String,
    context_id: i64,
    page_seq: u64,
}

#[derive(Default)]
struct PageInnerState {
    initialized: bool,
    init_error: Option<String>,
    closed: bool,
    crashed: bool,
    active_target_id: Option<String>,
    provisional_target_id: Option<String>,
    provisional_main_frame_id: Option<String>,
    main_frame_id: String,
    last_url: String,
    last_document_status: Option<u16>,
    last_provisional_error: Option<String>,
    active_nav_loader_id: Option<String>,
    nav_counter: u64,
    frame_tree: HashMap<String, TrackedFrame>,
    contexts_by_target: HashMap<String, TargetContexts>,
    viewport: ViewportConfig,
    media_emulation: MediaEmulationState,
    page_extra_headers: BTreeMap<String, String>,
    page_init_scripts: Vec<String>,
    exposed_bindings: HashSet<String>,
    binding_installed: bool,
    intercept_dialogs: bool,
    dialog_queue: VecDeque<InterceptedDialogPayload>,
    pending_dialogs: HashMap<String, PendingDialog>,
    intercept_file_chooser: bool,
    file_chooser_queue: VecDeque<InterceptedFileChooserPayload>,
    file_choosers: HashMap<String, PendingFileChooser>,
    binding_queue: VecDeque<ExposedBindingCallPayload>,
    pending_bindings: HashMap<String, PendingBindingCall>,
    network: WkNetworkState,
    workers: WkWorkersState,
    screencast_generation: u64,
    screencast_tx: Option<mpsc::Sender<ScreencastFrame>>,
    handles: HandleRegistry,
    input: WkInputState,
}

impl PageInnerState {
    fn all_live_targets(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(ref tid) = self.active_target_id {
            out.push(tid.clone());
        }
        if let Some(ref ptid) = self.provisional_target_id {
            if !out.contains(ptid) {
                out.push(ptid.clone());
            }
        }
        out
    }

    fn main_context_id(&self, frame_id: &str) -> Option<(String, i64)> {
        let tid = self.active_target_id.as_ref()?;
        let ctxs = self.contexts_by_target.get(tid)?;
        let cid = *ctxs.main_by_frame.get(frame_id)?;
        Some((tid.clone(), cid))
    }

    fn utility_context_id(&self, frame_id: &str) -> Option<(String, i64, bool)> {
        let tid = self.active_target_id.as_ref()?;
        let ctxs = self.contexts_by_target.get(tid)?;
        let cid = *ctxs.utility_by_frame.get(frame_id)?;
        let bootstrapped = ctxs.bootstrapped_utility.contains(&cid);
        Some((tid.clone(), cid, bootstrapped))
    }
}

pub(crate) struct PageSharedState {
    pub(crate) ctx: Arc<ContextShared>,
    pub(crate) page_proxy_id: String,
    pub(crate) events_tx: broadcast::Sender<EngineRawEvent>,
    state: Mutex<PageInnerState>,
    init_notify: Arc<Notify>,
    nav_notify: Arc<Notify>,
    ctx_notify: Arc<Notify>,
    route_notify: Arc<Notify>,
    dialog_notify: Arc<Notify>,
    file_chooser_notify: Arc<Notify>,
    binding_notify: Arc<Notify>,
    event_loop: Mutex<Option<JoinHandle<()>>>,
}

impl PageSharedState {
    pub(crate) fn spawn(
        ctx: Arc<ContextShared>,
        page_proxy_id: String,
        viewport: ViewportConfig,
        rx: mpsc::UnboundedReceiver<WkEvent>,
    ) -> Arc<Self> {
        let (events_tx, _) = broadcast::channel(256);
        let initial = PageInnerState {
            viewport,
            ..PageInnerState::default()
        };

        let shared = Arc::new(Self {
            ctx,
            page_proxy_id,
            events_tx,
            state: Mutex::new(initial),
            init_notify: Arc::new(Notify::new()),
            nav_notify: Arc::new(Notify::new()),
            ctx_notify: Arc::new(Notify::new()),
            route_notify: Arc::new(Notify::new()),
            dialog_notify: Arc::new(Notify::new()),
            file_chooser_notify: Arc::new(Notify::new()),
            binding_notify: Arc::new(Notify::new()),
            event_loop: Mutex::new(None),
        });

        let loop_shared = Arc::clone(&shared);
        let handle = tokio::spawn(run_page_event_loop(loop_shared, rx));
        if let Ok(mut guard) = shared.event_loop.try_lock() {
            *guard = Some(handle);
        }
        shared
    }

    pub(crate) async fn wait_initialized(&self, timeout: Duration) -> Result<(), EngineError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.init_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let st = self.state.lock().await;
                if let Some(ref err) = st.init_error {
                    return Err(EngineError::Internal(err.clone()));
                }
                if st.closed {
                    return Err(EngineError::Disconnected("WebKit page closed during init".into()));
                }
                if st.initialized {
                    return Ok(());
                }
            }

            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Err(EngineError::coded(
                    ErrorCode::EngineUnavailable,
                    format!(
                        "timed out waiting for Linux WebKit initial target on pageProxy {}",
                        self.page_proxy_id
                    ),
                    true,
                ));
            }
        }
    }

    pub(crate) async fn wait_popup_initial_load(&self, deadline: tokio::time::Instant) {
        loop {
            let notified = self.nav_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let st = self.state.lock().await;
                if st.closed || st.crashed {
                    return;
                }
                if let Some(main) = st.frame_tree.get(&st.main_frame_id) {
                    if !main.url.is_empty() && main.url != "about:blank" && main.loaded {
                        return;
                    }
                }
            }

            if tokio::time::Instant::now() >= deadline {
                return;
            }
            let step = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .min(Duration::from_millis(150));
            let _ = tokio::time::timeout(step, notified).await;
        }
    }

    pub(crate) async fn active_target_id(&self) -> Option<String> {
        self.state.lock().await.active_target_id.clone()
    }

    pub(crate) async fn mark_closed(&self) {
        {
            let mut st = self.state.lock().await;
            st.closed = true;
            st.screencast_tx = None;
        }
        self.init_notify.notify_waiters();
        self.nav_notify.notify_waiters();
        self.ctx_notify.notify_waiters();
        self.route_notify.notify_waiters();
        self.dialog_notify.notify_waiters();
        self.file_chooser_notify.notify_waiters();
        self.binding_notify.notify_waiters();
        if let Some(handle) = self.event_loop.lock().await.take() {
            handle.abort();
        }
    }

    pub(crate) async fn handle_provisional_load_failed(
        &self,
        loader_id: Option<String>,
        error_text: String,
    ) {
        let lower = error_text.to_ascii_lowercase();
        if lower.contains("load request cancelled") || lower.contains("load request canceled") {
            return;
        }
        if lower.contains("frame load interrupted") {
            let _ = self.events_tx.send(EngineRawEvent::MainFrameNavigationEnded);
            return;
        }
        {
            let mut st = self.state.lock().await;
            let is_stale = matches!(
                (
                    st.active_nav_loader_id.as_deref(),
                    loader_id.as_deref().filter(|s| !s.is_empty()),
                ),
                (Some(active), Some(got)) if got != active
            );
            if is_stale {
                return;
            }
            st.last_provisional_error = Some(error_text);
        }
        let _ = self.events_tx.send(EngineRawEvent::MainFrameNavigationEnded);
        self.nav_notify.notify_waiters();
    }

    pub(crate) async fn calculate_bootstrap_script(&self) -> String {
        let mut scripts: Vec<String> = Vec::new();
        // Inject locale/timezone/Worker emulation BEFORE user/clock init scripts so a fake clock
        // added later wraps the emulated `Date` and `Intl` globals cleanly.
        {
            let loc = self.ctx.locale.lock().await.clone();
            let tz = self.ctx.timezone_id.lock().await.clone();
            if loc.is_some() || tz.is_some() {
                scripts.push(fill_emulation_shim(
                    EMULATION_SHIM_JS,
                    loc.as_deref(),
                    tz.as_deref(),
                ));
            }
        }
        if !self.ctx.config.is_mobile {
            scripts.push("delete window.orientation".to_string());
            scripts.push("delete window.ondevicemotion".to_string());
            scripts.push("delete window.ondeviceorientation".to_string());
        }
        if self.ctx.config.has_touch {
            scripts.push(
                "try { if (navigator.maxTouchPoints === 0) Object.defineProperty(Navigator.prototype, 'maxTouchPoints', { get: () => 5, configurable: true }); } catch (_) {}"
                    .to_string(),
            );
        }
        scripts.push(
            r#"if (!window.safari) window.safari = { pushNotification: { toString() { return "[object SafariRemoteNotification]"; } } };"#
                .to_string(),
        );
        scripts.push(
            "if (!window.GestureEvent) window.GestureEvent = function GestureEvent() {};"
                .to_string(),
        );
        scripts.push(MAIN_WORLD_SECRET_TRACK_JS.to_string());
        if self.ctx.config.block_service_workers {
            scripts.push(BLOCK_SERVICE_WORKERS_INIT_SCRIPT.to_string());
        }
        {
            let ctx_scripts = self.ctx.init_scripts.lock().await;
            scripts.extend(ctx_scripts.iter().cloned());
        }
        {
            let seeds = self.ctx.origin_seeds.lock().await;
            scripts.extend(seeds.values().cloned());
        }
        {
            let st = self.state.lock().await;
            scripts.extend(st.page_init_scripts.iter().cloned());
            for bname in &st.exposed_bindings {
                scripts.push(wk_expose_binding_wrapper_js(bname));
            }
        }
        scripts.join(";\n")
    }

    pub(crate) async fn update_bootstrap_script(&self) {
        let source = self.calculate_bootstrap_script().await;
        let targets = self.state.lock().await.all_live_targets();
        for tid in targets {
            let _ = self
                .ctx
                .conn
                .call_target(
                    &self.page_proxy_id,
                    &tid,
                    "Page.setBootstrapScript",
                    Some(json!({ "source": &source })),
                )
                .await;
        }
    }

    pub(crate) async fn update_extra_headers(&self) {
        let page_hdrs = self.state.lock().await.page_extra_headers.clone();
        let merged = self.ctx.compute_merged_headers(&page_hdrs).await;
        let targets = self.state.lock().await.all_live_targets();
        for tid in targets {
            let _ = self
                .ctx
                .conn
                .call_target(
                    &self.page_proxy_id,
                    &tid,
                    "Network.setExtraHTTPHeaders",
                    Some(json!({ "headers": &merged })),
                )
                .await;
        }
    }

    pub(crate) async fn should_intercept_requests(&self) -> bool {
        let has_routes = self.state.lock().await.network.interception_enabled();
        has_routes || self.ctx.needs_origin_scoped_auth_interception().await
    }

    pub(crate) async fn sync_interception_state(&self) {
        let enabled = self.should_intercept_requests().await;
        let targets = self.state.lock().await.all_live_targets();
        for tid in targets {
            apply_interception_state(&self.ctx.conn, &self.page_proxy_id, &tid, enabled).await;
        }
    }

    pub(crate) async fn update_offline(&self, offline: bool) {
        let targets = self.state.lock().await.all_live_targets();
        for tid in targets {
            let _ = self
                .ctx
                .conn
                .call_target(
                    &self.page_proxy_id,
                    &tid,
                    "Network.setEmulateOfflineState",
                    Some(json!({ "offline": offline })),
                )
                .await;
        }
    }

    async fn apply_media_to_target(&self, target_id: &str, media: &MediaEmulationState) {
        let ppid = &self.page_proxy_id;
        let conn = &self.ctx.conn;
        let media_str = media.media.as_deref().unwrap_or("");
        let _ = conn
            .call_target(
                ppid,
                target_id,
                "Page.setEmulatedMedia",
                Some(json!({ "media": media_str })),
            )
            .await;

        let cs_val = match media.color_scheme.as_deref() {
            Some("light") => Some("Light"),
            Some("dark") => Some("Dark"),
            _ => None,
        };
        let mut cs_params = json!({ "name": "PrefersColorScheme" });
        if let Some(v) = cs_val {
            cs_params["value"] = json!(v);
        }
        let _ = conn
            .call_target(ppid, target_id, "Page.overrideUserPreference", Some(cs_params))
            .await;

        let rm_val = match media.reduced_motion.as_deref() {
            Some("reduce") => Some("Reduce"),
            Some("no-preference") => Some("NoPreference"),
            _ => None,
        };
        let mut rm_params = json!({ "name": "PrefersReducedMotion" });
        if let Some(v) = rm_val {
            rm_params["value"] = json!(v);
        }
        let _ = conn
            .call_target(ppid, target_id, "Page.overrideUserPreference", Some(rm_params))
            .await;

        let fc_val = match media.forced_colors.as_deref() {
            Some("active") => Some("Active"),
            Some("none") => Some("None"),
            _ => None,
        };
        let mut fc_params = json!({});
        if let Some(v) = fc_val {
            fc_params["forcedColors"] = json!(v);
        }
        let _ = conn
            .call_target(ppid, target_id, "Page.setForcedColors", Some(fc_params))
            .await;

        let ct_val = match media.contrast.as_deref() {
            Some("more") => Some("More"),
            Some("no-preference") => Some("NoPreference"),
            _ => None,
        };
        let mut ct_params = json!({ "name": "PrefersContrast" });
        if let Some(v) = ct_val {
            ct_params["value"] = json!(v);
        }
        let _ = conn
            .call_target(ppid, target_id, "Page.overrideUserPreference", Some(ct_params))
            .await;
    }

    async fn apply_viewport_on_proxy(&self, vp: &ViewportConfig) -> Result<(), EngineError> {
        if self.ctx.config.no_viewport {
            return Ok(());
        }
        self.ctx
            .conn
            .call_page_proxy(
                &self.page_proxy_id,
                "Emulation.setDeviceMetricsOverride",
                Some(json!({
                    "width": vp.width,
                    "height": vp.height,
                    "fixedLayout": self.ctx.config.is_mobile,
                    "deviceScaleFactor": vp.device_scale_factor,
                })),
            )
            .await?;
        if self.ctx.config.is_mobile {
            let angle = if vp.width > vp.height { 90 } else { 0 };
            let _ = self
                .ctx
                .conn
                .call_page_proxy(
                    &self.page_proxy_id,
                    "Emulation.setOrientationOverride",
                    Some(json!({ "angle": angle })),
                )
                .await;
        }
        let targets = self.state.lock().await.all_live_targets();
        for tid in targets {
            let _ = self
                .ctx
                .conn
                .call_target(
                    &self.page_proxy_id,
                    &tid,
                    "Page.setScreenSizeOverride",
                    Some(json!({
                        "width": vp.width,
                        "height": vp.height,
                    })),
                )
                .await;
        }
        Ok(())
    }
}

async fn initialize_page_proxy_session(shared: &Arc<PageSharedState>) -> Result<(), EngineError> {
    let conn = &shared.ctx.conn;
    let ppid = &shared.page_proxy_id;

    conn.call_page_proxy(ppid, "Dialog.enable", None).await?;
    let _ = conn
        .call_page_proxy(
            ppid,
            "Emulation.setActiveAndFocused",
            Some(json!({ "active": true })),
        )
        .await;

    if !shared.ctx.config.javascript_enabled {
        let _ = conn
            .call_page_proxy(
                ppid,
                "Emulation.setJavaScriptEnabled",
                Some(json!({ "enabled": false })),
            )
            .await;
    }

    let vp = shared.state.lock().await.viewport.clone();
    shared.apply_viewport_on_proxy(&vp).await?;

    let http_creds = shared.ctx.http_credentials.lock().await.clone();
    let proxy_creds = shared.ctx.config.proxy_credentials.as_ref();
    if http_creds.is_some() || proxy_creds.is_some() {
        let params = build_auth_credentials_params(http_creds.as_ref(), proxy_creds);
        let _ = conn
            .call_page_proxy(ppid, "Emulation.setAuthCredentials", Some(params))
            .await;
    }

    let perms = shared.ctx.permissions.lock().await.clone();
    for (origin, list) in perms {
        let _ = conn
            .call_page_proxy(
                ppid,
                "Emulation.grantPermissions",
                Some(json!({
                    "origin": origin,
                    "permissions": list,
                })),
            )
            .await;
    }
    Ok(())
}

fn ingest_frame_tree(
    map: &mut HashMap<String, TrackedFrame>,
    main_frame_id: &mut String,
    node: &Value,
) {
    let frame = &node["frame"];
    if let Some(fid) = frame["id"].as_str() {
        let parent = frame["parentId"].as_str().map(ToString::to_string);
        let url = frame["url"].as_str().unwrap_or_default().to_string();
        let name = frame["name"].as_str().unwrap_or_default().to_string();
        if parent.is_none() {
            *main_frame_id = fid.to_string();
        }
        map.insert(
            fid.to_string(),
            TrackedFrame {
                frame_id: fid.to_string(),
                parent_frame_id: parent,
                name,
                url,
                dom_content_loaded: true,
                loaded: true,
                same_document: false,
                nav_seq: 1,
            },
        );
    }
    if let Some(children) = node["childFrames"].as_array() {
        for child in children {
            ingest_frame_tree(map, main_frame_id, child);
        }
    }
}

async fn initialize_target_session(
    shared: &Arc<PageSharedState>,
    target_id: &str,
    provisional: bool,
) -> Result<(), EngineError> {
    let conn = &shared.ctx.conn;
    let ppid = &shared.page_proxy_id;

    // Page agent must be enabled before Runtime, and resource tree received before contexts (`wkPage.js`).
    let (enable_res, tree_res) = tokio::join!(
        conn.call_target(ppid, target_id, "Page.enable", None),
        conn.call_target(ppid, target_id, "Page.getResourceTree", None),
    );
    enable_res?;
    let tree = tree_res?;

    if let Some(ft) = tree.get("frameTree") {
        let mut st = shared.state.lock().await;
        if provisional {
            if let Some(fid) = ft["frame"]["id"].as_str() {
                st.provisional_main_frame_id = Some(fid.to_string());
            }
        } else {
            st.frame_tree.clear();
            let mut main_id = String::new();
            ingest_frame_tree(&mut st.frame_tree, &mut main_id, ft);
            if !main_id.is_empty() {
                st.main_frame_id = main_id.clone();
                if let Some(mf) = st.frame_tree.get(&main_id) {
                    st.last_url = mf.url.clone();
                }
                conn.set_main_frame_id(ppid, &main_id);
            }
        }
    }

    let _ = tokio::join!(
        conn.call_target(ppid, target_id, "Runtime.enable", None),
        conn.call_target(
            ppid,
            target_id,
            "Page.createUserWorld",
            Some(json!({ "name": UTILITY_WORLD_NAME })),
        ),
        conn.call_target(ppid, target_id, "Console.enable", None),
        conn.call_target(ppid, target_id, "Network.enable", None),
        conn.call_target(ppid, target_id, "Worker.enable", None),
    );

    let (
        binding_installed,
        route_interception_enabled,
        intercept_file_chooser,
        vp,
        media,
        page_hdrs,
    ) = {
        let st = shared.state.lock().await;
        (
            st.binding_installed,
            st.network.interception_enabled(),
            st.intercept_file_chooser,
            st.viewport.clone(),
            st.media_emulation.clone(),
            st.page_extra_headers.clone(),
        )
    };
    let interception_enabled =
        route_interception_enabled || shared.ctx.needs_origin_scoped_auth_interception().await;

    if binding_installed {
        let _ = conn
            .call_target(
                ppid,
                target_id,
                "Runtime.addBinding",
                Some(json!({ "name": WK_INTERNAL_BINDING_NAME })),
            )
            .await;
    }

    if interception_enabled {
        apply_interception_state(conn, ppid, target_id, true).await;
    }

    let _ = conn
        .call_target(
            ppid,
            target_id,
            "Page.overrideUserAgent",
            Some(json!({ "value": &shared.ctx.config.user_agent })),
        )
        .await;

    let bootstrap = shared.calculate_bootstrap_script().await;
    if !bootstrap.is_empty() {
        let _ = conn
            .call_target(
                ppid,
                target_id,
                "Page.setBootstrapScript",
                Some(json!({ "source": &bootstrap })),
            )
            .await;
    }

    if shared.ctx.config.bypass_csp {
        let _ = conn
            .call_target(
                ppid,
                target_id,
                "Page.setBypassCSP",
                Some(json!({ "enabled": true })),
            )
            .await;
    }

    if !shared.ctx.config.no_viewport {
        let _ = conn
            .call_target(
                ppid,
                target_id,
                "Page.setScreenSizeOverride",
                Some(json!({ "width": vp.width, "height": vp.height })),
            )
            .await;
    }

    if media.is_active() {
        shared.apply_media_to_target(target_id, &media).await;
    }

    let merged_headers = shared.ctx.compute_merged_headers(&page_hdrs).await;
    if !merged_headers.is_empty() {
        let _ = conn
            .call_target(
                ppid,
                target_id,
                "Network.setExtraHTTPHeaders",
                Some(json!({ "headers": merged_headers })),
            )
            .await;
    }

    if shared.ctx.offline.load(Ordering::Acquire) {
        let _ = conn
            .call_target(
                ppid,
                target_id,
                "Network.setEmulateOfflineState",
                Some(json!({ "offline": true })),
            )
            .await;
    }

    let _ = conn
        .call_target(
            ppid,
            target_id,
            "Page.setTouchEmulationEnabled",
            Some(json!({ "enabled": shared.ctx.config.has_touch })),
        )
        .await;

    if let Some(tz) = shared.ctx.timezone_id.lock().await.clone() {
        let _ = conn
            .call_target(
                ppid,
                target_id,
                "Page.setTimeZone",
                Some(json!({ "timeZone": tz })),
            )
            .await;
    }

    if intercept_file_chooser {
        let _ = conn
            .call_target(
                ppid,
                target_id,
                "Page.setInterceptFileChooserDialog",
                Some(json!({ "enabled": true })),
            )
            .await;
    }

    let is_mobile = shared.ctx.config.is_mobile;
    for (setting, value) in [
        ("DeviceOrientationEventEnabled", is_mobile),
        ("FullScreenEnabled", !is_mobile),
        ("NotificationsEnabled", !is_mobile),
        ("PointerLockEnabled", !is_mobile),
        ("InputTypeMonthEnabled", is_mobile),
        ("InputTypeWeekEnabled", is_mobile),
        ("FixedBackgroundsPaintRelativeToDocument", is_mobile),
    ] {
        conn.send_target_fire_and_forget(
            ppid,
            target_id,
            "Page.overrideSetting",
            Some(json!({ "setting": setting, "value": value })),
        );
    }

    Ok(())
}

fn extract_origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    Some(format!("{}://{}", scheme.to_ascii_lowercase(), host_port))
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn resolve_console_message(
    shared: &Arc<PageSharedState>,
    target_id: Option<&str>,
    event: &Value,
) -> Option<TelemetryEventKind> {
    let msg = &event["message"];
    if !msg.is_object() {
        return None;
    }
    let msg_type = msg["type"].as_str().unwrap_or("log");
    let level = msg["level"].as_str().unwrap_or("log");
    let source = msg["source"].as_str().unwrap_or("");
    let text = msg["text"].as_str().unwrap_or_default();

    if level == "error" && source == "javascript" {
        let mut full = text.to_string();
        if let Some(frames) = msg["stackTrace"]["callFrames"].as_array() {
            for frame in frames {
                let fn_name = frame["functionName"].as_str().unwrap_or("unknown");
                let url = frame["url"].as_str().unwrap_or("");
                let line = frame["lineNumber"].as_u64().unwrap_or(0);
                let col = frame["columnNumber"].as_u64().unwrap_or(0);
                full.push_str(&format!("\n    at {fn_name} ({url}:{line}:{col})"));
            }
        }
        return Some(TelemetryEventKind::UncaughtError {
            message: full,
            frame_origin: None,
        });
    }

    let derived_type = if msg_type == "log" {
        level
    } else if msg_type == "timing" {
        "timeEnd"
    } else {
        msg_type
    };

    let mut args = Vec::new();
    let mut rendered_parts = Vec::new();
    if let Some(params) = msg["parameters"].as_array() {
        for p in params.iter().take(64) {
            let p_type = p["type"].as_str().unwrap_or("undefined");
            let p_subtype = p["subtype"].as_str();
            let preview = if p_subtype == Some("null") {
                Some("null".to_string())
            } else {
                p["description"]
                    .as_str()
                    .map(ToString::to_string)
                    .or_else(|| {
                        p.get("value").map(|v| match v {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        })
                    })
                    .or_else(|| Some(p_type.to_string()))
            };
            if let Some(ref pr) = preview {
                rendered_parts.push(pr.clone());
            }
            let (value, unserializable) = if p_type == "undefined" {
                (None, false)
            } else if p_subtype == Some("null") {
                (Some(Value::Null), false)
            } else if let Some(v) = p.get("value") {
                (Some(v.clone()), false)
            } else if let (true, Some(tid), Some(oid)) =
                (p_type == "object", target_id, p["objectId"].as_str())
            {
                let call_res = shared
                    .ctx
                    .conn
                    .call_target_with_timeout(
                        &shared.page_proxy_id,
                        tid,
                        "Runtime.callFunctionOn",
                        Some(json!({
                            "objectId": oid,
                            "functionDeclaration": "function() { const s = JSON.stringify(this); return typeof s === 'string' && s.length <= 65536 ? s : undefined; }",
                            "returnByValue": true,
                        })),
                        Duration::from_secs(1),
                    )
                    .await;
                shared.ctx.conn.send_target_fire_and_forget(
                    &shared.page_proxy_id,
                    tid,
                    "Runtime.releaseObject",
                    Some(json!({ "objectId": oid })),
                );
                match call_res {
                    Ok(res) if !res["wasThrown"].as_bool().unwrap_or(false) => {
                        if let Some(json_str) = res["result"]["value"].as_str() {
                            match serde_json::from_str::<Value>(json_str) {
                                Ok(parsed) => (Some(parsed), false),
                                Err(_) => (None, true),
                            }
                        } else {
                            (None, true)
                        }
                    }
                    _ => (None, true),
                }
            } else {
                (None, true)
            };
            args.push(ConsoleArg {
                value,
                preview,
                unserializable,
            });
        }
    }

    let final_text = if !text.is_empty() {
        text.to_string()
    } else {
        rendered_parts.join(" ")
    };

    let url = msg["url"].as_str().unwrap_or_default();
    let line = msg["line"].as_u64().unwrap_or(1).saturating_sub(1) as u32;
    let col = msg["column"].as_u64().unwrap_or(1).saturating_sub(1) as u32;
    let location = if !url.is_empty() || msg.get("line").is_some() {
        Some(ConsoleLocation {
            url: url.to_string(),
            line_number: line,
            column_number: col,
        })
    } else {
        None
    };

    match derived_type {
        "error" => Some(TelemetryEventKind::ConsoleError {
            message: final_text,
            frame_origin: None,
            args,
            location,
        }),
        "warning" | "warn" => Some(TelemetryEventKind::ConsoleWarn {
            message: final_text,
            frame_origin: None,
            args,
            location,
        }),
        other => Some(TelemetryEventKind::ConsoleInfo {
            level: other.to_string(),
            message: final_text,
            frame_origin: None,
            args,
            location,
        }),
    }
}

async fn run_page_event_loop(
    shared: Arc<PageSharedState>,
    mut rx: mpsc::UnboundedReceiver<WkEvent>,
) {
    // Dedicated FIFO worker resolves console object/array args in arrival order without blocking
    // the page event loop. Bounded channel prevents OOM if a hostile page floods console.log.
    let (console_tx, mut console_rx) = mpsc::channel::<(Option<String>, Value)>(256);
    let file_chooser_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_FILE_CHOOSER_PROBES));
    let console_shared = Arc::clone(&shared);
    let _console_worker = AbortOnDrop(tokio::spawn(async move {
        while let Some((tid, params)) = console_rx.recv().await {
            if let Some(telem) =
                resolve_console_message(&console_shared, tid.as_deref(), &params).await
            {
                let _ = console_shared
                    .events_tx
                    .send(EngineRawEvent::Telemetry(telem));
            }
        }
    }));

    while let Some(ev) = rx.recv().await {
        match ev.method.as_str() {
            "Target.targetCreated" => {
                let info = &ev.params["targetInfo"];
                let target_type = info["type"].as_str().unwrap_or("");
                if target_type == "frame" {
                    continue;
                }
                let Some(target_id) = info["targetId"].as_str().map(ToString::to_string) else {
                    continue;
                };
                let is_provisional = info["isProvisional"].as_bool().unwrap_or(false);
                let is_paused = info["isPaused"].as_bool().unwrap_or(false);

                if !is_provisional {
                    {
                        let mut st = shared.state.lock().await;
                        st.active_target_id = Some(target_id.clone());
                        st.contexts_by_target.entry(target_id.clone()).or_default();
                    }
                    let init_shared = Arc::clone(&shared);
                    tokio::spawn(async move {
                        let res = async {
                            initialize_page_proxy_session(&init_shared).await?;
                            initialize_target_session(&init_shared, &target_id, false).await?;
                            Ok::<(), EngineError>(())
                        }
                        .await;
                        if is_paused {
                            init_shared.ctx.conn.send_page_proxy_fire_and_forget(
                                &init_shared.page_proxy_id,
                                "Target.resume",
                                Some(json!({ "targetId": &target_id })),
                            );
                        }
                        {
                            let mut st = init_shared.state.lock().await;
                            match res {
                                Ok(()) => st.initialized = true,
                                Err(err) => st.init_error = Some(err.to_string()),
                            }
                        }
                        init_shared.init_notify.notify_waiters();
                    });
                } else {
                    {
                        let mut st = shared.state.lock().await;
                        st.provisional_target_id = Some(target_id.clone());
                        st.provisional_main_frame_id = None;
                        st.contexts_by_target.entry(target_id.clone()).or_default();
                    }
                    let init_shared = Arc::clone(&shared);
                    tokio::spawn(async move {
                        let _ = initialize_target_session(&init_shared, &target_id, true).await;
                        if is_paused {
                            init_shared.ctx.conn.send_page_proxy_fire_and_forget(
                                &init_shared.page_proxy_id,
                                "Target.resume",
                                Some(json!({ "targetId": &target_id })),
                            );
                        }
                    });
                }
            }
            "Target.didCommitProvisionalTarget" => {
                let old_id = ev.params["oldTargetId"].as_str().unwrap_or_default();
                let new_id = ev.params["newTargetId"].as_str().unwrap_or_default();
                if new_id.is_empty() {
                    continue;
                }
                let mut st = shared.state.lock().await;
                st.active_target_id = Some(new_id.to_string());
                st.provisional_target_id = None;
                st.contexts_by_target.remove(old_id);
                st.workers.clear();
                st.last_provisional_error = None;
                st.active_nav_loader_id = None;
                st.network.in_flight.retain(|_, req| req.target_id != old_id);
                st.network
                    .stashed_requests
                    .retain(|_, (tid, _)| tid != old_id);
                if let Some(new_main_fid) = st.provisional_main_frame_id.take() {
                    let prev_url = st.last_url.clone();
                    let nav_seq = st.nav_counter;
                    st.frame_tree.clear();
                    st.main_frame_id = new_main_fid.clone();
                    st.frame_tree.insert(
                        new_main_fid.clone(),
                        TrackedFrame {
                            frame_id: new_main_fid.clone(),
                            parent_frame_id: None,
                            name: String::new(),
                            url: prev_url,
                            dom_content_loaded: false,
                            loaded: false,
                            same_document: false,
                            nav_seq,
                        },
                    );
                    shared
                        .ctx
                        .conn
                        .set_main_frame_id(&shared.page_proxy_id, &new_main_fid);
                }
                drop(st);
                shared.ctx_notify.notify_waiters();
                shared.nav_notify.notify_waiters();
            }
            "Target.targetDestroyed" => {
                let tid = ev.params["targetId"].as_str().unwrap_or_default();
                let crashed = ev.params["crashed"].as_bool().unwrap_or(false);
                let mut emit_crash = false;
                let mut active_removed = false;
                {
                    let mut st = shared.state.lock().await;
                    st.contexts_by_target.remove(tid);
                    if st.provisional_target_id.as_deref() == Some(tid) {
                        st.provisional_target_id = None;
                        st.provisional_main_frame_id = None;
                    } else if st.active_target_id.as_deref() == Some(tid) {
                        st.active_target_id = None;
                        active_removed = true;
                        if crashed {
                            st.crashed = true;
                            emit_crash = true;
                        }
                    }
                }
                if emit_crash {
                    let _ = shared.events_tx.send(EngineRawEvent::TargetCrashed {
                        reason: "WebKit page target crashed".to_string(),
                    });
                    shared.nav_notify.notify_waiters();
                    shared.ctx_notify.notify_waiters();
                } else if active_removed {
                    shared.ctx_notify.notify_waiters();
                }
            }
            "Page.frameAttached" => {
                let fid = ev.params["frameId"].as_str().unwrap_or_default();
                let parent = ev.params["parentFrameId"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                if fid.is_empty() {
                    continue;
                }
                let is_active = {
                    let mut st = shared.state.lock().await;
                    if ev.target_id.is_some() && ev.target_id != st.active_target_id {
                        false
                    } else {
                        let nav_seq = st.nav_counter;
                        st.frame_tree.entry(fid.to_string()).or_insert_with(|| TrackedFrame {
                            frame_id: fid.to_string(),
                            parent_frame_id: parent.clone(),
                            name: String::new(),
                            url: String::new(),
                            dom_content_loaded: false,
                            loaded: false,
                            same_document: false,
                            nav_seq,
                        });
                        if parent.is_none() && st.main_frame_id.is_empty() {
                            st.main_frame_id = fid.to_string();
                            shared
                                .ctx
                                .conn
                                .set_main_frame_id(&shared.page_proxy_id, fid);
                        }
                        true
                    }
                };
                if is_active {
                    let _ = shared.events_tx.send(EngineRawEvent::Telemetry(
                        TelemetryEventKind::FrameAttached {
                            frame_id: fid.to_string(),
                            parent_frame_id: parent,
                            name: String::new(),
                            url: String::new(),
                        },
                    ));
                }
            }
            "Page.frameDetached" => {
                let fid = ev.params["frameId"].as_str().unwrap_or_default();
                if fid.is_empty() {
                    continue;
                }
                let mut st = shared.state.lock().await;
                st.frame_tree.remove(fid);
                st.network
                    .in_flight
                    .retain(|_, req| req.frame_id.as_deref() != Some(fid));
                if let Some(tid) = ev.target_id.as_deref() {
                    if let Some(ctxs) = st.contexts_by_target.get_mut(tid) {
                        ctxs.main_by_frame.remove(fid);
                        if let Some(cid) = ctxs.utility_by_frame.remove(fid) {
                            ctxs.bootstrapped_utility.remove(&cid);
                        }
                    }
                }
                drop(st);
                shared.ctx_notify.notify_waiters();
                let _ = shared.events_tx.send(EngineRawEvent::Telemetry(
                    TelemetryEventKind::FrameDetached {
                        frame_id: fid.to_string(),
                    },
                ));
            }
            "Page.frameNavigated" => {
                let frame = &ev.params["frame"];
                let fid = frame["id"].as_str().unwrap_or_default();
                if fid.is_empty() {
                    continue;
                }
                let parent = frame["parentId"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let url = frame["url"].as_str().unwrap_or_default().to_string();
                let name = frame["name"].as_str().unwrap_or_default().to_string();
                let loader_id = frame["loaderId"].as_str().filter(|s| !s.is_empty());
                let is_main = parent.is_none();

                let should_emit = {
                    let mut st = shared.state.lock().await;
                    if ev.target_id.is_some() && ev.target_id != st.active_target_id {
                        false
                    } else {
                        st.nav_counter += 1;
                        let nav_seq = st.nav_counter;
                        if let Some(tid) = ev.target_id.as_deref() {
                            if let Some(ctxs) = st.contexts_by_target.get_mut(tid) {
                                ctxs.main_by_frame.remove(fid);
                                if let Some(cid) = ctxs.utility_by_frame.remove(fid) {
                                    ctxs.bootstrapped_utility.remove(&cid);
                                }
                            }
                        }
                        if is_main {
                            st.workers.clear();
                            st.main_frame_id = fid.to_string();
                            st.last_url = url.clone();
                            st.last_provisional_error = None;
                            st.active_nav_loader_id = None;
                            // Clear stale in-flight requests from previous documents so smart
                            // settle never waits for unconsumed fetches left behind on navigation.
                            st.network.in_flight.retain(|_, req| {
                                match (loader_id, req.loader_id.as_deref()) {
                                    (Some(cur), Some(req_lid)) => req_lid == cur,
                                    _ => req.resource_type == "document" && req.url == url,
                                }
                            });
                            shared
                                .ctx
                                .conn
                                .set_main_frame_id(&shared.page_proxy_id, fid);
                        } else {
                            st.network.in_flight.retain(|_, req| {
                                if req.frame_id.as_deref() != Some(fid) {
                                    return true;
                                }
                                match (loader_id, req.loader_id.as_deref()) {
                                    (Some(cur), Some(req_lid)) => req_lid == cur,
                                    _ => false,
                                }
                            });
                        }
                        st.frame_tree.insert(
                            fid.to_string(),
                            TrackedFrame {
                                frame_id: fid.to_string(),
                                parent_frame_id: parent.clone(),
                                name: name.clone(),
                                url: url.clone(),
                                dom_content_loaded: false,
                                loaded: false,
                                same_document: false,
                                nav_seq,
                            },
                        );
                        true
                    }
                };
                if should_emit {
                    if is_main {
                        let _ = shared
                            .events_tx
                            .send(EngineRawEvent::FrameNavigated { url: url.clone() });
                        let _ = shared
                            .events_tx
                            .send(EngineRawEvent::MainFrameNavigationCommitted {
                                url: url.clone(),
                            });
                    }
                    let _ = shared.events_tx.send(EngineRawEvent::Telemetry(
                        TelemetryEventKind::FrameNavigated {
                            frame_id: fid.to_string(),
                            parent_frame_id: parent,
                            name,
                            url,
                        },
                    ));
                    shared.ctx_notify.notify_waiters();
                    shared.nav_notify.notify_waiters();
                }
            }
            "Page.navigatedWithinDocument" => {
                let fid = ev.params["frameId"].as_str().unwrap_or_default();
                let url = ev.params["url"].as_str().unwrap_or_default().to_string();
                if fid.is_empty() {
                    continue;
                }
                let (is_main, parent, name) = {
                    let mut st = shared.state.lock().await;
                    let is_main = st.main_frame_id == fid;
                    if is_main {
                        st.last_url = url.clone();
                    }
                    st.nav_counter += 1;
                    let nav_seq = st.nav_counter;
                    if let Some(entry) = st.frame_tree.get_mut(fid) {
                        entry.url = url.clone();
                        entry.same_document = true;
                        entry.nav_seq = nav_seq;
                        (is_main, entry.parent_frame_id.clone(), entry.name.clone())
                    } else {
                        (is_main, None, String::new())
                    }
                };
                if is_main {
                    let _ = shared
                        .events_tx
                        .send(EngineRawEvent::FrameNavigated { url: url.clone() });
                    let _ = shared
                        .events_tx
                        .send(EngineRawEvent::MainFrameNavigationCommitted { url: url.clone() });
                }
                let _ = shared.events_tx.send(EngineRawEvent::Telemetry(
                    TelemetryEventKind::FrameNavigated {
                        frame_id: fid.to_string(),
                        parent_frame_id: parent,
                        name,
                        url,
                    },
                ));
                shared.nav_notify.notify_waiters();
            }
            "Page.willCheckNavigationPolicy" => {
                let fid = ev.params["frameId"].as_str().unwrap_or_default();
                let should_emit = {
                    let st = shared.state.lock().await;
                    st.provisional_target_id.is_none() && st.main_frame_id == fid
                };
                if should_emit {
                    let _ = shared
                        .events_tx
                        .send(EngineRawEvent::MainFrameNavigationRequested);
                }
            }
            "Page.didCheckNavigationPolicy" => {
                let fid = ev.params["frameId"].as_str().unwrap_or_default();
                let cancel = ev.params["cancel"].as_bool().unwrap_or(false);
                if cancel {
                    let should_emit = {
                        let st = shared.state.lock().await;
                        st.provisional_target_id.is_none() && st.main_frame_id == fid
                    };
                    if should_emit {
                        let _ = shared
                            .events_tx
                            .send(EngineRawEvent::MainFrameNavigationEnded);
                    }
                }
            }
            "Page.domContentEventFired" => {
                let fid = ev.params["frameId"].as_str().unwrap_or_default();
                {
                    let mut st = shared.state.lock().await;
                    if let Some(entry) = st.frame_tree.get_mut(fid) {
                        entry.dom_content_loaded = true;
                    }
                }
                shared.nav_notify.notify_waiters();
            }
            "Page.loadEventFired" => {
                let fid = ev.params["frameId"].as_str().unwrap_or_default();
                {
                    let mut st = shared.state.lock().await;
                    if let Some(entry) = st.frame_tree.get_mut(fid) {
                        entry.dom_content_loaded = true;
                        entry.loaded = true;
                    }
                }
                shared.nav_notify.notify_waiters();
            }
            "Runtime.executionContextCreated" => {
                let ctx = &ev.params["context"];
                let Some(ctx_id) = ctx["id"].as_i64() else {
                    continue;
                };
                let Some(frame_id) = ctx["frameId"].as_str() else {
                    continue;
                };
                let Some(target_id) = ev.target_id.as_deref() else {
                    continue;
                };
                let ctx_type = ctx["type"].as_str().unwrap_or("");
                let name = ctx["name"].as_str().unwrap_or("");
                {
                    let mut st = shared.state.lock().await;
                    let entry = st
                        .contexts_by_target
                        .entry(target_id.to_string())
                        .or_default();
                    if ctx_type == "normal" {
                        entry.main_by_frame.insert(frame_id.to_string(), ctx_id);
                    } else if ctx_type == "user" && name == UTILITY_WORLD_NAME {
                        entry.utility_by_frame.insert(frame_id.to_string(), ctx_id);
                    }
                }
                shared.ctx_notify.notify_waiters();
            }
            "Runtime.bindingCalled" => {
                let context_id = ev.params["contextId"].as_i64().unwrap_or(0);
                let arg_str = ev.params["argument"].as_str().unwrap_or_default();
                let target_id = ev.target_id.clone().unwrap_or_default();
                if let Ok(parsed) = serde_json::from_str::<Value>(arg_str) {
                    let name = parsed["name"].as_str().unwrap_or_default().to_string();
                    let page_seq = parsed["seq"].as_u64().unwrap_or(0);
                    let args = parsed["args"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    let is_main_frame = parsed["isMainFrame"].as_bool().unwrap_or(true);
                    let frame_url = parsed["frameUrl"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    let frame_name = parsed["frameName"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    let call_id = next_id("wk-bind");
                    let enqueued = {
                        let mut st = shared.state.lock().await;
                        if st.exposed_bindings.contains(&name)
                            && st.pending_bindings.len() < MAX_QUEUED_EVENTS
                            && st.binding_queue.len() < MAX_QUEUED_EVENTS
                        {
                            st.pending_bindings.insert(
                                call_id.clone(),
                                PendingBindingCall {
                                    target_id,
                                    context_id,
                                    page_seq,
                                },
                            );
                            st.binding_queue.push_back(ExposedBindingCallPayload {
                                call_id,
                                name,
                                args,
                                is_main_frame,
                                frame_url,
                                frame_name,
                            });
                            true
                        } else {
                            false
                        }
                    };
                    if enqueued {
                        shared.binding_notify.notify_waiters();
                    }
                }
            }
            "Console.messageAdded" => {
                let _ = console_tx.try_send((ev.target_id, ev.params));
            }
            "Dialog.javascriptDialogOpening" => {
                let dialog_type = ev.params["type"].as_str().unwrap_or("alert").to_string();
                let message = ev.params["message"].as_str().unwrap_or_default().to_string();
                let default_value = ev.params["defaultPrompt"]
                    .as_str()
                    .map(ToString::to_string);
                let _ = shared.events_tx.send(EngineRawEvent::Telemetry(
                    TelemetryEventKind::Dialog {
                        dialog_type: dialog_type.clone(),
                        message: message.clone(),
                    },
                ));

                let intercepted = {
                    let mut st = shared.state.lock().await;
                    if st.intercept_dialogs
                        && st.pending_dialogs.len() < MAX_QUEUED_EVENTS
                        && st.dialog_queue.len() < MAX_QUEUED_EVENTS
                    {
                        let dialog_id = next_id("wk-dlg");
                        st.pending_dialogs.insert(
                            dialog_id.clone(),
                            PendingDialog {
                                dialog_type: dialog_type.clone(),
                            },
                        );
                        st.dialog_queue.push_back(InterceptedDialogPayload {
                            dialog_id,
                            dialog_type,
                            message,
                            default_value,
                        });
                        true
                    } else {
                        false
                    }
                };
                if intercepted {
                    shared.dialog_notify.notify_waiters();
                } else {
                    // Auto-dismiss when no handler is registered so the page never stalls.
                    shared.ctx.conn.send_page_proxy_fire_and_forget(
                        &shared.page_proxy_id,
                        "Dialog.handleJavaScriptDialog",
                        Some(json!({ "accept": false })),
                    );
                }
            }
            "Page.fileChooserOpened" => {
                let object_id = ev.params["element"]["objectId"]
                    .as_str()
                    .map(ToString::to_string);
                let target_id = ev.target_id.clone();
                if let (Some(oid), Some(tid)) = (object_id, target_id) {
                    let can_enqueue = {
                        let st = shared.state.lock().await;
                        st.intercept_file_chooser
                            && st.file_choosers.len() < MAX_QUEUED_EVENTS
                            && st.file_chooser_queue.len() < MAX_QUEUED_EVENTS
                    };
                    if let (true, Ok(permit)) =
                        (can_enqueue, file_chooser_sem.clone().try_acquire_owned())
                    {
                        let fc_shared = Arc::clone(&shared);
                        tokio::spawn(async move {
                            let _permit = permit;
                            let is_multiple = fc_shared
                                .ctx
                                .conn
                                .call_target_with_timeout(
                                    &fc_shared.page_proxy_id,
                                    &tid,
                                    "Runtime.callFunctionOn",
                                    Some(json!({
                                        "objectId": &oid,
                                        "functionDeclaration": "function() { return !!this.multiple; }",
                                        "returnByValue": true,
                                    })),
                                    Duration::from_secs(2),
                                )
                                .await
                                .ok()
                                .and_then(|v| v["result"]["value"].as_bool())
                                .unwrap_or(false);
                            let chooser_id = next_id("wk-fc");
                            let stored = {
                                let mut st = fc_shared.state.lock().await;
                                if st.intercept_file_chooser
                                    && st.file_choosers.len() < MAX_QUEUED_EVENTS
                                    && st.file_chooser_queue.len() < MAX_QUEUED_EVENTS
                                {
                                    st.file_choosers.insert(
                                        chooser_id.clone(),
                                        PendingFileChooser {
                                            target_id: tid.clone(),
                                            object_id: oid.clone(),
                                        },
                                    );
                                    st.file_chooser_queue.push_back(
                                        InterceptedFileChooserPayload {
                                            chooser_id,
                                            is_multiple,
                                            backend_node_id: None,
                                            selector: None,
                                        },
                                    );
                                    true
                                } else {
                                    false
                                }
                            };
                            if stored {
                                fc_shared.file_chooser_notify.notify_waiters();
                            } else {
                                fc_shared.ctx.conn.send_target_fire_and_forget(
                                    &fc_shared.page_proxy_id,
                                    &tid,
                                    "Runtime.releaseObject",
                                    Some(json!({ "objectId": &oid })),
                                );
                            }
                        });
                    } else {
                        shared.ctx.conn.send_target_fire_and_forget(
                            &shared.page_proxy_id,
                            &tid,
                            "Runtime.releaseObject",
                            Some(json!({ "objectId": &oid })),
                        );
                    }
                }
            }
            "Network.requestWillBeSent" => {
                let url = ev.params["request"]["url"].as_str().unwrap_or_default();
                if url.starts_with("data:") || url.starts_with("about:") {
                    continue;
                }
                let Some(request_id) = ev.params["requestId"].as_str() else {
                    continue;
                };
                let target_id = ev.target_id.clone().unwrap_or_default();
                let has_redirect = ev.params.get("redirectResponse").is_some_and(|v| !v.is_null());
                let origin_auth_interception =
                    shared.ctx.needs_origin_scoped_auth_interception().await;

                let mut emit_events: Vec<TelemetryEventKind> = Vec::new();
                {
                    let mut st = shared.state.lock().await;
                    if (st.network.interception_enabled() || origin_auth_interception)
                        && !has_redirect
                    {
                        st.network
                            .stashed_requests
                            .insert(request_id.to_string(), (target_id, ev.params.clone()));
                    } else {
                        let hop_override = if has_redirect {
                            if let Some(prev) = st.network.in_flight.remove(request_id) {
                                if !prev.target_id.is_empty() {
                                    st.network.record_response_target(
                                        &prev.hop_id,
                                        &prev.target_id,
                                        &prev.request_id,
                                    );
                                }
                                emit_events.push(build_response_telemetry_event(
                                    &prev,
                                    &ev.params["redirectResponse"],
                                    None,
                                    ev.params["timestamp"].as_f64(),
                                ));
                                Some(next_redirect_hop(&prev))
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let tracked =
                            build_tracked_request(&st, &target_id, &ev.params, hop_override);
                        emit_events.push(build_request_started_event(&tracked));
                        st.network
                            .in_flight
                            .insert(request_id.to_string(), tracked);
                    }
                }
                for telem in emit_events {
                    let _ = shared.events_tx.send(EngineRawEvent::Telemetry(telem));
                }
            }
            "Network.requestIntercepted" => {
                let Some(request_id) = ev.params["requestId"].as_str() else {
                    continue;
                };
                let target_id = ev.target_id.clone().unwrap_or_default();
                let http_creds = shared.ctx.http_credentials.lock().await.clone();
                let (matched_payload, started_ev, continue_tid, continue_headers) = {
                    let mut st = shared.state.lock().await;
                    if let Some((orig_tid, req_ev)) = st.network.stashed_requests.remove(request_id)
                    {
                        let tid = if target_id.is_empty() {
                            orig_tid
                        } else {
                            target_id.clone()
                        };
                        let mut tracked = build_tracked_request(&st, &tid, &req_ev, None);
                        let matches = st.network.route_matcher.is_match(&tracked.url);
                        let can_enqueue = st.network.pending_intercepts.len() < MAX_QUEUED_EVENTS
                            && st.network.intercept_queue.len() < MAX_QUEUED_EVENTS;
                        if matches && can_enqueue {
                            st.network
                                .in_flight
                                .insert(request_id.to_string(), tracked.clone());
                            // Hold `RequestStarted` until `resolve_route_intercept` runs so any
                            // `route.continue({ url, method, headers, postData })` rewrite is
                            // reflected in the emitted `RequestStarted` event.
                            let intercept_id = next_id("wk-route");
                            st.network.pending_intercepts.insert(
                                intercept_id.clone(),
                                PendingIntercept {
                                    target_id: tid.clone(),
                                    request_id: request_id.to_string(),
                                },
                            );
                            let payload = InterceptedRequestPayload {
                                intercept_id,
                                url: tracked.url,
                                method: tracked.method,
                                resource_type: tracked.resource_type,
                                headers: tracked.request_headers,
                                post_data: tracked.post_data,
                                frame_origin: tracked.frame_origin,
                                request_id: Some(tracked.hop_id),
                                frame_id: tracked.frame_id,
                                frame_url: tracked.frame_url,
                            };
                            st.network.intercept_queue.push_back(payload);
                            (true, None, tid, None)
                        } else {
                            let auth_headers = origin_scoped_always_auth_header_for(
                                http_creds.as_ref(),
                                &tracked.url,
                            )
                            .and_then(|auth_val| {
                                let hdrs = build_continue_headers_with_auth(
                                    &req_ev["request"]["headers"],
                                    &auth_val,
                                )?;
                                tracked
                                    .request_headers
                                    .insert("authorization".to_string(), auth_val);
                                Some(hdrs)
                            });
                            let started = build_request_started_event(&tracked);
                            st.network
                                .in_flight
                                .insert(request_id.to_string(), tracked);
                            (false, Some(started), tid, auth_headers)
                        }
                    } else {
                        (false, None, target_id.clone(), None)
                    }
                };
                if let Some(started) = started_ev {
                    let _ = shared.events_tx.send(EngineRawEvent::Telemetry(started));
                }
                if matched_payload {
                    shared.route_notify.notify_waiters();
                } else {
                    let mut params = json!({ "requestId": request_id });
                    if let Some(hdrs) = continue_headers {
                        params["headers"] = json!(hdrs);
                    }
                    shared.ctx.conn.send_target_fire_and_forget(
                        &shared.page_proxy_id,
                        &continue_tid,
                        "Network.interceptWithRequest",
                        Some(params),
                    );
                }
            }
            "Network.responseReceived" => {
                let Some(request_id) = ev.params["requestId"].as_str() else {
                    continue;
                };
                let target_id = ev.target_id.clone().unwrap_or_default();
                let mut emit = Vec::new();
                let mut became_idle = false;
                {
                    let mut st = shared.state.lock().await;
                    if let Some((orig_tid, req_ev)) = st.network.stashed_requests.remove(request_id)
                    {
                        let tid = if target_id.is_empty() {
                            orig_tid
                        } else {
                            target_id.clone()
                        };
                        let tracked = build_tracked_request(&st, &tid, &req_ev, None);
                        emit.push(build_request_started_event(&tracked));
                        st.network
                            .in_flight
                            .insert(request_id.to_string(), tracked);
                    }
                    let tracked_opt = st.network.in_flight.get(request_id).cloned().or_else(|| {
                        let resp_url = ev.params["response"]["url"]
                            .as_str()
                            .unwrap_or_default();
                        if resp_url.is_empty()
                            || resp_url.starts_with("data:")
                            || resp_url.starts_with("about:")
                        {
                            return None;
                        }
                        let frame_id = ev.params["frameId"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string);
                        let frame_url = frame_id
                            .as_deref()
                            .and_then(|fid| st.frame_tree.get(fid))
                            .map(|f| f.url.clone())
                            .filter(|u| !u.is_empty())
                            .or_else(|| {
                                (!st.last_url.is_empty()).then(|| st.last_url.clone())
                            });
                        let frame_origin = frame_id
                            .as_deref()
                            .filter(|fid| *fid != st.main_frame_id)
                            .and(frame_url.as_deref())
                            .and_then(extract_origin);
                        let resource_type = ev.params["type"]
                            .as_str()
                            .map(|s| s.to_ascii_lowercase())
                            .unwrap_or_else(|| "other".to_string());
                        let ts = ev.params["timestamp"].as_f64().unwrap_or(0.0);
                        Some(TrackedRequest {
                            request_id: request_id.to_string(),
                            hop_id: request_id.to_string(),
                            redirect_count: 0,
                            target_id: target_id.clone(),
                            loader_id: ev.params["loaderId"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .map(ToString::to_string),
                            url: resp_url.to_string(),
                            method: "GET".to_string(),
                            resource_type,
                            frame_id,
                            frame_url,
                            frame_origin,
                            request_headers: BTreeMap::new(),
                            post_data: None,
                            timestamp_s: ts,
                            wall_time_ms: 0.0,
                            redirected_from: None,
                        })
                    });
                    if let Some(tracked) = tracked_opt {
                        if !target_id.is_empty() {
                            st.network.record_response_target(
                                &tracked.hop_id,
                                &target_id,
                                request_id,
                            );
                        }
                        emit.push(build_response_telemetry_event(
                            &tracked,
                            &ev.params["response"],
                            None,
                            ev.params["timestamp"].as_f64(),
                        ));
                        let status = ev.params["response"]["status"].as_u64().unwrap_or(0);
                        if tracked.resource_type == "document"
                            && (tracked.frame_id.as_deref() == Some(st.main_frame_id.as_str())
                                || tracked.frame_id.is_none()
                                || st.provisional_main_frame_id.as_deref()
                                    == tracked.frame_id.as_deref())
                        {
                            if let Ok(code) = u16::try_from(status) {
                                if code > 0 {
                                    st.last_document_status = Some(code);
                                }
                            }
                        }
                        if status == 204 && tracked.resource_type == "document" {
                            st.network.in_flight.remove(request_id);
                            became_idle = st.network.in_flight.is_empty();
                        }
                    }
                }
                for telem in emit {
                    let _ = shared.events_tx.send(EngineRawEvent::Telemetry(telem));
                }
                if became_idle {
                    shared.nav_notify.notify_waiters();
                }
            }
            "Network.loadingFinished" => {
                if let Some(request_id) = ev.params["requestId"].as_str() {
                    let became_idle = {
                        let mut st = shared.state.lock().await;
                        st.network.in_flight.remove(request_id);
                        st.network.stashed_requests.remove(request_id);
                        st.network.in_flight.is_empty()
                    };
                    if became_idle {
                        shared.nav_notify.notify_waiters();
                    }
                }
            }
            "Network.loadingFailed" => {
                let Some(request_id) = ev.params["requestId"].as_str() else {
                    continue;
                };
                let target_id = ev.target_id.clone().unwrap_or_default();
                let error_text = ev.params["errorText"]
                    .as_str()
                    .unwrap_or("net::ERR_FAILED");
                let mut emit = Vec::new();
                let became_idle = {
                    let mut st = shared.state.lock().await;
                    if let Some((orig_tid, req_ev)) = st.network.stashed_requests.remove(request_id)
                    {
                        let tid = if target_id.is_empty() {
                            orig_tid
                        } else {
                            target_id.clone()
                        };
                        let tracked = build_tracked_request(&st, &tid, &req_ev, None);
                        emit.push(build_request_started_event(&tracked));
                        emit.push(build_request_failed_event(&tracked, error_text));
                    } else if let Some(tracked) = st.network.in_flight.remove(request_id) {
                        emit.push(build_request_failed_event(&tracked, error_text));
                    }
                    st.network.in_flight.is_empty()
                };
                for telem in emit {
                    let _ = shared.events_tx.send(EngineRawEvent::Telemetry(telem));
                }
                if became_idle {
                    shared.nav_notify.notify_waiters();
                }
            }
            "Network.webSocketCreated" => {
                if let (Some(rid), Some(url)) = (
                    ev.params["requestId"].as_str(),
                    ev.params["url"].as_str(),
                ) {
                    shared
                        .state
                        .lock()
                        .await
                        .network
                        .websockets
                        .insert(rid.to_string(), url.to_string());
                }
            }
            "Network.webSocketClosed" => {
                if let Some(rid) = ev.params["requestId"].as_str() {
                    shared.state.lock().await.network.websockets.remove(rid);
                }
            }
            "Worker.workerCreated" => {
                if let (Some(tid), Some(wid)) =
                    (ev.target_id.as_deref(), ev.params["workerId"].as_str())
                {
                    let url = ev.params["url"].as_str().unwrap_or_default();
                    shared
                        .state
                        .lock()
                        .await
                        .workers
                        .on_worker_created(tid, wid, url);
                    initialize_worker_async(&shared.ctx.conn, &shared.page_proxy_id, tid, wid);
                }
            }
            "Worker.workerTerminated" => {
                if let Some(wid) = ev.params["workerId"].as_str() {
                    shared
                        .state
                        .lock()
                        .await
                        .workers
                        .on_worker_terminated(wid);
                }
            }
            "Worker.dispatchMessageFromWorker" => {
                if let Some(msg_str) = ev.params["message"].as_str() {
                    if let Ok(inner) = serde_json::from_str::<Value>(msg_str) {
                        if inner["method"].as_str() == Some("Console.messageAdded") {
                            let _ = console_tx.try_send((None, inner["params"].clone()));
                        }
                    }
                }
            }
            "Screencast.screencastFrame" => {
                let (generation, tx_opt) = {
                    let st = shared.state.lock().await;
                    (st.screencast_generation, st.screencast_tx.clone())
                };
                shared.ctx.conn.send_page_proxy_fire_and_forget(
                    &shared.page_proxy_id,
                    "Screencast.screencastFrameAck",
                    Some(json!({ "generation": generation })),
                );
                if let (Some(tx), Some(b64)) = (tx_opt, ev.params["data"].as_str()) {
                    if let Ok(jpeg_bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                        let width = ev.params["deviceWidth"].as_u64().unwrap_or(0) as u32;
                        let height = ev.params["deviceHeight"].as_u64().unwrap_or(0) as u32;
                        let ts = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(0);
                        let _ = tx.try_send(ScreencastFrame {
                            jpeg_bytes,
                            width,
                            height,
                            timestamp_ms: ts,
                        });
                    }
                }
            }
            _ => {
                debug!("unhandled WebKit event {}", ev.method);
            }
        }
    }
}

fn build_tracked_request(
    st: &PageInnerState,
    target_id: &str,
    ev: &Value,
    hop_override: Option<(String, u32, String)>,
) -> TrackedRequest {
    let request_id = ev["requestId"].as_str().unwrap_or_default().to_string();
    let (hop_id, redirect_count, redirected_from) = match hop_override {
        Some((hid, count, from)) => (hid, count, Some(from)),
        None => (request_id.clone(), 0, None),
    };
    let loader_id = ev["loaderId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let url = ev["request"]["url"].as_str().unwrap_or_default().to_string();
    let method = ev["request"]["method"]
        .as_str()
        .unwrap_or("GET")
        .to_string();
    let resource_type = ev["type"]
        .as_str()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "other".to_string());
    let frame_id = ev["frameId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let frame_url = frame_id
        .as_deref()
        .and_then(|fid| st.frame_tree.get(fid))
        .map(|f| f.url.clone());
    let frame_origin = frame_id
        .as_deref()
        .filter(|fid| *fid != st.main_frame_id)
        .and(frame_url.as_deref())
        .and_then(extract_origin);
    let request_headers = parse_wk_headers(&ev["request"]["headers"], false);
    let post_data = decode_wk_post_data(&ev["request"]["postData"]);
    let timestamp_s = ev["timestamp"].as_f64().unwrap_or(0.0);
    let wall_time_ms = ev["walltime"].as_f64().unwrap_or(0.0) * 1000.0;

    TrackedRequest {
        request_id,
        hop_id,
        redirect_count,
        target_id: target_id.to_string(),
        loader_id,
        url,
        method,
        resource_type,
        frame_id,
        frame_url,
        frame_origin,
        request_headers,
        post_data,
        timestamp_s,
        wall_time_ms,
        redirected_from,
    }
}

struct LinuxWebKitNavigationSignals<'a> {
    page: &'a LinuxWebKitPage,
    rx: broadcast::Receiver<EngineRawEvent>,
    dialogs: broadcast::Receiver<EngineRawEvent>,
}

#[async_trait]
impl NavigationSignals for LinuxWebKitNavigationSignals<'_> {
    async fn wait(
        mut self: Box<Self>,
        deadline: tokio::time::Instant,
    ) -> Result<Option<String>, EngineError> {
        let budget = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(Duration::from_millis(500));
        let epilogue = self
            .page
            .eval_internal_json_with_timeout("void 0", false, budget.as_millis() as u64);
        let dialogs = &mut self.dialogs;
        let dialog_opened = async move {
            loop {
                match dialogs.recv().await {
                    Ok(EngineRawEvent::Telemetry(TelemetryEventKind::Dialog { .. })) => return,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => std::future::pending::<()>().await,
                }
            }
        };
        tokio::select! {
            _ = epilogue => {}
            _ = dialog_opened => {}
        }
        playright_engine::await_requested_navigation(&mut self.rx, deadline, |ev| match ev {
            EngineRawEvent::MainFrameNavigationRequested => Some(NavigationSignal::Requested),
            EngineRawEvent::MainFrameNavigationCommitted { url } => {
                Some(NavigationSignal::Committed(url.clone()))
            }
            EngineRawEvent::MainFrameNavigationEnded | EngineRawEvent::TargetCrashed { .. } => {
                Some(NavigationSignal::Ended)
            }
            _ => None,
        })
        .await
    }
}

struct LinuxWebKitHitGuard<'a> {
    page: &'a LinuxWebKitPage,
    dialogs: broadcast::Receiver<EngineRawEvent>,
}

#[async_trait]
impl HitGuard for LinuxWebKitHitGuard<'_> {
    async fn finish(mut self: Box<Self>) -> HitTarget {
        let stop = self.page.eval_internal_json_with_timeout(
            HIT_GUARD_STOP_JS,
            false,
            HIT_GUARD_STOP_BUDGET.as_millis() as u64,
        );
        let dialogs = &mut self.dialogs;
        let dialog_opened = async move {
            loop {
                match dialogs.recv().await {
                    Ok(EngineRawEvent::Telemetry(TelemetryEventKind::Dialog { .. })) => return,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => std::future::pending::<()>().await,
                }
            }
        };
        tokio::select! {
            biased;
            answer = stop => HitTarget::from_stop(answer),
            _ = dialog_opened => HitTarget::Reached,
        }
    }
}

pub(crate) struct LinuxWebKitPage {
    shared: Arc<PageSharedState>,
}

impl LinuxWebKitPage {
    pub(crate) fn new(shared: Arc<PageSharedState>) -> Self {
        Self { shared }
    }

    fn conn(&self) -> &WkConnection {
        &self.shared.ctx.conn
    }

    fn ppid(&self) -> &str {
        &self.shared.page_proxy_id
    }

    fn is_nav_interrupted(err: &EngineError) -> bool {
        let msg = err.to_string();
        msg.contains("Execution context was destroyed")
            || msg.contains("Cannot find context")
            || msg.contains("No execution context")
            || msg.contains("WebKit target destroyed")
            || msg.contains("Target was destroyed")
            || msg.contains("Missing execution context")
            || msg.contains("Missing executionContextId")
            || msg.contains("Missing injected script")
            || msg.contains("Inspected target navigated")
    }

    async fn require_active_target(&self) -> Result<(String, String), EngineError> {
        let st = self.shared.state.lock().await;
        if st.closed {
            return Err(EngineError::Disconnected("WebKit page is closed".into()));
        }
        if st.crashed {
            return Err(EngineError::Disconnected("WebKit page crashed".into()));
        }
        let tid = st.active_target_id.clone().ok_or_else(|| {
            EngineError::Disconnected("WebKit page has no active target".into())
        })?;
        Ok((tid, st.main_frame_id.clone()))
    }

    async fn wait_main_context(
        &self,
        frame_id: &str,
        timeout: Duration,
    ) -> Result<(String, i64), EngineError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.shared.ctx_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let st = self.shared.state.lock().await;
                if st.closed || st.crashed {
                    return Err(EngineError::Disconnected("WebKit page closed".into()));
                }
                let effective_fid = if frame_id.is_empty() || frame_id == "main" {
                    st.main_frame_id.as_str()
                } else {
                    frame_id
                };
                if let Some(pair) = st.main_context_id(effective_fid) {
                    return Ok(pair);
                }
            }

            if tokio::time::Instant::now() >= deadline {
                return Err(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    format!("No execution context available for frame '{frame_id}'"),
                    true,
                ));
            }
            let step = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .min(Duration::from_millis(100));
            let _ = tokio::time::timeout(step, notified).await;
        }
    }

    async fn wait_utility_context(
        &self,
        frame_id: &str,
        timeout: Duration,
    ) -> Result<(String, i64, bool), EngineError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut requested_world = false;
        loop {
            let notified = self.shared.ctx_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let tid_for_world = {
                let st = self.shared.state.lock().await;
                if st.closed || st.crashed {
                    return Err(EngineError::Disconnected("WebKit page closed".into()));
                }
                let effective_fid = if frame_id.is_empty() || frame_id == "main" {
                    st.main_frame_id.as_str()
                } else {
                    frame_id
                };
                if let Some(triple) = st.utility_context_id(effective_fid) {
                    return Ok(triple);
                }
                st.active_target_id.clone()
            };

            if !requested_world {
                requested_world = true;
                if let Some(tid) = tid_for_world {
                    self.conn().send_target_fire_and_forget(
                        self.ppid(),
                        &tid,
                        "Page.createUserWorld",
                        Some(json!({ "name": UTILITY_WORLD_NAME })),
                    );
                }
            }

            if tokio::time::Instant::now() >= deadline {
                return Err(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    format!("No utility execution context available for frame '{frame_id}'"),
                    true,
                ));
            }
            let step = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .min(Duration::from_millis(100));
            let _ = tokio::time::timeout(step, notified).await;
        }
    }

    async fn wait_context_invalidated(&self, target_id: &str, context_id: i64) {
        loop {
            let notified = self.shared.ctx_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let st = self.shared.state.lock().await;
                if st.closed
                    || st.crashed
                    || st.active_target_id.as_deref() != Some(target_id)
                    || !context_still_present(&st, target_id, context_id)
                {
                    return;
                }
            }
            notified.await;
        }
    }

    async fn map_main_ctx_nav_err(&self, tid: &str, cid: i64, err: EngineError) -> EngineError {
        if Self::is_nav_interrupted(&err) {
            {
                let mut st = self.shared.state.lock().await;
                if let Some(ctxs) = st.contexts_by_target.get_mut(tid) {
                    ctxs.main_by_frame.retain(|_, v| *v != cid);
                }
            }
            return EngineError::coded(
                ErrorCode::ScriptEvaluationError,
                "Execution context was destroyed",
                true,
            );
        }
        err
    }

    async fn eval_in_context(
        &self,
        target_id: &str,
        context_id: i64,
        script: &str,
        await_promise: bool,
        timeout: Duration,
    ) -> Result<Value, EngineError> {
        if !await_promise {
            let res = self
                .conn()
                .call_target_with_timeout(
                    self.ppid(),
                    target_id,
                    "Runtime.evaluate",
                    Some(json!({
                        "expression": script,
                        "contextId": context_id,
                        "returnByValue": true,
                    })),
                    timeout,
                )
                .await?;
            if res["wasThrown"].as_bool().unwrap_or(false) {
                let msg = res["result"]["description"]
                    .as_str()
                    .or_else(|| res["result"]["value"].as_str())
                    .unwrap_or("JS evaluation error");
                return Err(EngineError::coded(
                    ErrorCode::ScriptEvaluationError,
                    msg.to_string(),
                    false,
                ));
            }
            return Ok(res["result"]["value"].clone());
        }

        // WebKit's Runtime.evaluate does not support awaitPromise; evaluate to a handle then
        // await via Runtime.callFunctionOn(..., awaitPromise: true) (`wkExecutionContext.js`).
        let eval_res = self
            .conn()
            .call_target_with_timeout(
                self.ppid(),
                target_id,
                "Runtime.evaluate",
                Some(json!({
                    "expression": script,
                    "contextId": context_id,
                    "returnByValue": false,
                })),
                timeout,
            )
            .await?;
        if eval_res["wasThrown"].as_bool().unwrap_or(false) {
            let msg = eval_res["result"]["description"]
                .as_str()
                .or_else(|| eval_res["result"]["value"].as_str())
                .unwrap_or("JS evaluation error");
            return Err(EngineError::coded(
                ErrorCode::ScriptEvaluationError,
                msg.to_string(),
                false,
            ));
        }

        let Some(oid) = eval_res["result"]["objectId"].as_str() else {
            return Ok(eval_res["result"]["value"].clone());
        };

        let call_fut = self.conn().call_target_with_timeout(
            self.ppid(),
            target_id,
            "Runtime.callFunctionOn",
            Some(json!({
                "objectId": oid,
                "functionDeclaration": "function() { return this; }",
                "returnByValue": true,
                "emulateUserGesture": true,
                "awaitPromise": true,
            })),
            timeout,
        );
        let call_res = tokio::select! {
            biased;
            res = call_fut => res,
            _ = self.wait_context_invalidated(target_id, context_id) => {
                Err(EngineError::coded(
                    ErrorCode::ScriptEvaluationError,
                    "Execution context was destroyed",
                    true,
                ))
            }
        };
        self.conn().send_target_fire_and_forget(
            self.ppid(),
            target_id,
            "Runtime.releaseObject",
            Some(json!({ "objectId": oid })),
        );
        let call_val = call_res?;
        if call_val["wasThrown"].as_bool().unwrap_or(false) {
            let msg = call_val["result"]["description"]
                .as_str()
                .or_else(|| call_val["result"]["value"].as_str())
                .unwrap_or("JS evaluation error");
            return Err(EngineError::coded(
                ErrorCode::ScriptEvaluationError,
                msg.to_string(),
                false,
            ));
        }
        Ok(call_val["result"]["value"].clone())
    }

    async fn eval_main_json_with_timeout(
        &self,
        frame_id: &str,
        script: &str,
        await_promise: bool,
        timeout_ms: u64,
    ) -> Result<Value, EngineError> {
        let rpc_timeout = Duration::from_millis(timeout_ms)
            .saturating_add(Duration::from_secs(5))
            .max(Duration::from_secs(10));
        for attempt in 0..2 {
            let (tid, cid) = match self
                .wait_main_context(frame_id, Duration::from_millis(timeout_ms.clamp(500, 3000)))
                .await
            {
                Ok(t) => t,
                Err(err) if attempt == 0 && Self::is_nav_interrupted(&err) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    continue;
                }
                Err(err) => return Err(err),
            };
            match self
                .eval_in_context(&tid, cid, script, await_promise, rpc_timeout)
                .await
            {
                Ok(v) => return Ok(v),
                Err(err) if Self::is_nav_interrupted(&err) => {
                    {
                        let mut st = self.shared.state.lock().await;
                        if let Some(ctxs) = st.contexts_by_target.get_mut(&tid) {
                            ctxs.main_by_frame.retain(|_, v| *v != cid);
                        }
                    }
                    if attempt == 0 {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        continue;
                    }
                    return Err(err);
                }
                Err(err) => return Err(err),
            }
        }
        Err(EngineError::Internal(
            "WebKit main world evaluation exhausted retries".into(),
        ))
    }

    async fn ensure_utility_bootstrapped(
        &self,
        target_id: &str,
        context_id: i64,
    ) -> Result<(), EngineError> {
        let _ = self
            .eval_in_context(
                target_id,
                context_id,
                playright_world_self_heal_js(),
                false,
                Duration::from_secs(5),
            )
            .await?;
        let mut st = self.shared.state.lock().await;
        if let Some(ctxs) = st.contexts_by_target.get_mut(target_id) {
            ctxs.bootstrapped_utility.insert(context_id);
        }
        Ok(())
    }

    async fn eval_internal_json_with_timeout(
        &self,
        script: &str,
        await_promise: bool,
        timeout_ms: u64,
    ) -> Result<Value, EngineError> {
        let rpc_timeout = Duration::from_millis(timeout_ms)
            .saturating_add(Duration::from_secs(5))
            .max(Duration::from_secs(10));

        for attempt in 0..2 {
            let (tid, cid, bootstrapped) = match self
                .wait_utility_context("main", Duration::from_millis(timeout_ms.clamp(500, 3000)))
                .await
            {
                Ok(t) => t,
                Err(err) if attempt == 0 && Self::is_nav_interrupted(&err) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    continue;
                }
                Err(err) => return Err(err),
            };

            if !bootstrapped {
                let _ = self.ensure_utility_bootstrapped(&tid, cid).await;
            }

            let val = match self
                .eval_in_context(&tid, cid, script, await_promise, rpc_timeout)
                .await
            {
                Ok(v) => v,
                Err(err) if Self::is_nav_interrupted(&err) => {
                    {
                        let mut st = self.shared.state.lock().await;
                        if let Some(ctxs) = st.contexts_by_target.get_mut(&tid) {
                            ctxs.utility_by_frame.retain(|_, v| *v != cid);
                            ctxs.bootstrapped_utility.remove(&cid);
                        }
                    }
                    if attempt == 0 {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        continue;
                    }
                    return Err(err);
                }
                Err(err) => return Err(err),
            };

            if val.as_str() == Some(LOCATOR_RUNTIME_SENTINEL) {
                self.ensure_utility_bootstrapped(&tid, cid).await?;
                return self
                    .eval_in_context(&tid, cid, script, await_promise, rpc_timeout)
                    .await;
            }
            return Ok(val);
        }

        Err(EngineError::Internal(
            "WebKit utility world evaluation exhausted retries".into(),
        ))
    }

    async fn eval_internal_with_nav_retry(
        &self,
        timeout_ms: u64,
        build_script: impl Fn(u64) -> String,
    ) -> Result<Value, EngineError> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let rem = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .as_millis() as u64;
            let script = build_script(rem);
            match self
                .eval_internal_json_with_timeout(&script, true, rem.max(250))
                .await
            {
                Ok(v) => return Ok(v),
                Err(err) if Self::is_nav_interrupted(&err) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(err);
                    }
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    async fn eval_main_with_nav_retry(
        &self,
        timeout_ms: u64,
        build_script: impl Fn(u64) -> String,
    ) -> Result<Value, EngineError> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let rem = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .as_millis() as u64;
            let script = build_script(rem);
            match self
                .eval_main_json_with_timeout("main", &script, true, rem.max(250))
                .await
            {
                Ok(v) => return Ok(v),
                Err(err) if Self::is_nav_interrupted(&err) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(err);
                    }
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Waits for `frame_id` to advance past `start_nav_seq` and reach `wait_until`.
    /// When `ignore_blank` is true, an in-flight initial `about:blank` commit/load on a freshly
    /// created page does not prematurely satisfy a navigation to a non-blank URL.
    /// Returns `(final_url, is_cross_document)`.
    async fn wait_for_frame_event(
        &self,
        frame_id: &str,
        start_nav_seq: u64,
        wait_until: &str,
        deadline: tokio::time::Instant,
        ignore_blank: bool,
    ) -> Result<(String, bool), EngineError> {
        let target_state = match wait_until {
            "commit" | "domcontentloaded" | "load" | "networkidle" => wait_until,
            _ => "load",
        };
        loop {
            let notified = self.shared.nav_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let st = self.shared.state.lock().await;
                if st.closed || st.crashed {
                    return Err(EngineError::Disconnected(
                        "WebKit page closed during navigation".into(),
                    ));
                }
                if let Some(ref prov_err) = st.last_provisional_error {
                    return Err(EngineError::coded(
                        ErrorCode::NavigationFailed,
                        prov_err.clone(),
                        false,
                    ));
                }
                let effective_fid = if frame_id.is_empty() || frame_id == "main" {
                    st.main_frame_id.as_str()
                } else {
                    frame_id
                };
                if let Some(frame) = st.frame_tree.get(effective_fid) {
                    let is_blank = frame.url.is_empty()
                        || frame.url.eq_ignore_ascii_case("about:blank");
                    let progressed = frame.nav_seq > start_nav_seq && !(ignore_blank && is_blank);
                    if progressed && frame.same_document {
                        return Ok((frame.url.clone(), false));
                    }
                    let satisfied = match target_state {
                        "commit" => progressed,
                        "domcontentloaded" => progressed && frame.dom_content_loaded,
                        "networkidle" => {
                            progressed && frame.loaded && st.network.in_flight.is_empty()
                        }
                        _ => progressed && frame.loaded,
                    };
                    if satisfied {
                        return Ok((frame.url.clone(), true));
                    }
                }
            }

            if tokio::time::Instant::now() >= deadline {
                return Err(EngineError::coded(
                    ErrorCode::NavigationTimeout,
                    format!("navigation timed out waiting for '{target_state}'"),
                    true,
                ));
            }
            let step = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .min(Duration::from_millis(200));
            let _ = tokio::time::timeout(step, notified).await;
        }
    }

    async fn resolve_utility_object_id(
        &self,
        fallback_css: Option<&str>,
        role_name: Option<(&str, &str)>,
        text_query: Option<&str>,
        timeout: Duration,
    ) -> Result<Option<(String, i64, String)>, EngineError> {
        let (tid, cid, bootstrapped) = self
            .wait_utility_context("main", timeout.min(Duration::from_secs(3)))
            .await?;
        if !bootstrapped {
            let _ = self.ensure_utility_bootstrapped(&tid, cid).await;
        }

        let expr = if role_name.is_some() || text_query.is_some() {
            build_resolve_selector_stub_js(fallback_css, role_name, text_query)
        } else {
            let css_json = serde_json::to_string(&fallback_css).unwrap_or_else(|_| "null".into());
            format!(
                "(() => {{ const css = {css_json}; {WK_RESOLVE_TARGET_EL_JS} return el || null; }})()"
            )
        };

        let mut res = self
            .conn()
            .call_target_with_timeout(
                self.ppid(),
                &tid,
                "Runtime.evaluate",
                Some(json!({
                    "expression": expr,
                    "contextId": cid,
                    "returnByValue": false,
                })),
                timeout,
            )
            .await?;

        if res["result"]["value"].as_str() == Some(LOCATOR_RUNTIME_SENTINEL) {
            let fallback_expr = build_resolve_selector_js(fallback_css, role_name, text_query);
            res = self
                .conn()
                .call_target_with_timeout(
                    self.ppid(),
                    &tid,
                    "Runtime.evaluate",
                    Some(json!({
                        "expression": fallback_expr,
                        "contextId": cid,
                        "returnByValue": false,
                    })),
                    timeout,
                )
                .await?;
        }

        if res["wasThrown"].as_bool().unwrap_or(false) {
            return Ok(None);
        }
        let oid = res["result"]["objectId"].as_str().map(ToString::to_string);
        Ok(oid.map(|id| (tid, cid, id)))
    }

    async fn register_handle(
        &self,
        object_id: String,
        target_id: String,
        frame_id: Option<String>,
    ) {
        let evicted = {
            let mut st = self.shared.state.lock().await;
            let reg = &mut st.handles;
            let mut to_evict = None;
            if !reg.handles.contains_key(&object_id) {
                while reg.handles.len() >= MAX_TRACKED_HANDLES {
                    let Some(old_id) = reg.order.pop_front() else {
                        break;
                    };
                    if let Some(meta) = reg.handles.remove(&old_id) {
                        to_evict = Some((old_id, meta.target_id));
                        break;
                    }
                }
                reg.order.push_back(object_id.clone());
            }
            reg.handles.insert(
                object_id,
                TrackedHandle {
                    target_id,
                    frame_id,
                },
            );
            to_evict
        };
        if let Some((old_id, old_tid)) = evicted {
            self.conn().send_target_fire_and_forget(
                self.ppid(),
                &old_tid,
                "Runtime.releaseObject",
                Some(json!({ "objectId": old_id })),
            );
        }
    }

    async fn remote_object_to_descriptor(
        &self,
        obj: &Value,
        target_id: &str,
        frame_id: Option<&str>,
    ) -> RemoteHandleDescriptor {
        let js_type = obj["type"].as_str().unwrap_or("undefined").to_string();
        let subtype = obj["subtype"].as_str().map(String::from);
        let description = obj["description"].as_str();
        let unserializable_value = if js_type == "number"
            && matches!(
                description,
                Some("NaN" | "-Infinity" | "Infinity" | "-0")
            ) {
            description.map(String::from)
        } else {
            None
        };
        let handle_id = obj["objectId"].as_str().map(String::from);
        let is_element = subtype.as_deref() == Some("node")
            && !description.unwrap_or("").starts_with('#');
        let value = if handle_id.is_none() {
            obj.get("value").cloned()
        } else {
            None
        };
        let preview = if is_element {
            format!("JSHandle@{}", description.unwrap_or("node"))
        } else if let Some(u) = unserializable_value.as_deref() {
            format!("JSHandle@{u}")
        } else if let Some(desc) = description {
            format!("JSHandle@{desc}")
        } else if let Some(v) = &value {
            match v {
                Value::Null => "JSHandle@null".to_string(),
                Value::Bool(b) => format!("JSHandle@{b}"),
                Value::Number(n) => format!("JSHandle@{n}"),
                Value::String(s) => format!("JSHandle@{s}"),
                _ => format!("JSHandle@{js_type}"),
            }
        } else {
            format!("JSHandle@{js_type}")
        };
        if let Some(oid) = handle_id.clone() {
            self.register_handle(oid, target_id.to_string(), frame_id.map(String::from))
                .await;
        }
        RemoteHandleDescriptor {
            handle_id,
            is_element,
            js_type,
            subtype,
            preview,
            value,
            unserializable_value,
            frame_id: frame_id.map(String::from),
        }
    }

    async fn poll_queue<T>(
        &self,
        timeout_ms: u64,
        notify: &Arc<Notify>,
        mut pop: impl FnMut(&mut PageInnerState) -> Option<T>,
    ) -> Option<T> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let mut st = self.shared.state.lock().await;
                if let Some(item) = pop(&mut st) {
                    return Some(item);
                }
                if st.closed || st.crashed || timeout_ms == 0 {
                    return None;
                }
            }

            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                let mut st = self.shared.state.lock().await;
                return pop(&mut st);
            }
        }
    }
}

fn wk_args_from_handle_args(args: &[HandleArg]) -> Vec<Value> {
    args.iter()
        .map(|arg| match arg {
            HandleArg::Value { value } => json!({ "value": value }),
            HandleArg::Handle { handle_id } => json!({ "objectId": handle_id }),
            HandleArg::Undefined => json!({}),
        })
        .collect()
}

#[async_trait]
impl EnginePage for LinuxWebKitPage {
    fn page_id(&self) -> &str {
        &self.shared.page_proxy_id
    }

    async fn navigate(&self, url: &str, timeout_ms: u64) -> Result<NavigationOutcome, EngineError> {
        self.navigate_with_referer(url, None, timeout_ms).await
    }

    async fn navigate_with_referer(
        &self,
        url: &str,
        referer: Option<&str>,
        timeout_ms: u64,
    ) -> Result<NavigationOutcome, EngineError> {
        if let Some(r) = referer {
            validate_referer_header(r)
                .map_err(|msg| EngineError::coded(ErrorCode::InvalidRequest, msg, false))?;
        }
        let deadline = tokio::time::Instant::now() + nav_timeout_duration(timeout_ms);
        let (_, frame_id) = self.require_active_target().await?;
        let (start_nav_seq, prev_url) = {
            let mut st = self.shared.state.lock().await;
            st.last_provisional_error = None;
            st.active_nav_loader_id = None;
            st.last_document_status = None;
            (st.nav_counter, st.last_url.clone())
        };

        let mut params = json!({
            "url": url,
            "pageProxyId": self.ppid(),
            "frameId": &frame_id,
        });
        if let Some(r) = referer {
            if !r.is_empty() {
                params["referrer"] = json!(r);
            }
        }

        let nav_res = self
            .conn()
            .call_browser_with_timeout(
                "Playwright.navigate",
                Some(params),
                deadline.saturating_duration_since(tokio::time::Instant::now()),
            )
            .await
            .map_err(|e| {
                if e.code() == ErrorCode::SettleTimeout {
                    EngineError::coded(
                        ErrorCode::NavigationTimeout,
                        format!("navigation timed out after {timeout_ms}ms: {e}"),
                        true,
                    )
                } else {
                    EngineError::coded(ErrorCode::NavigationFailed, e.to_string(), false)
                }
            })?;

        let loader_id = nav_res["loaderId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if let Some(ref lid) = loader_id {
            self.shared.state.lock().await.active_nav_loader_id = Some(lid.clone());
        }

        // Playwright.navigate omits loaderId both for same-document hash jumps AND when a
        // provisional cross-process navigation starts (e.g. `about:blank` -> `http://...`).
        // Only treat it as same-document when the target URL shares the current base URL.
        let is_same_doc_hash = loader_id.is_none()
            && url.contains('#')
            && prev_url.split('#').next().unwrap_or("") == url.split('#').next().unwrap_or("");

        let ignore_blank = !url.trim().to_ascii_lowercase().starts_with("about:");
        let final_url = if is_same_doc_hash {
            self.wait_for_frame_event(
                "main",
                start_nav_seq,
                "commit",
                (tokio::time::Instant::now() + Duration::from_millis(250)).min(deadline),
                false,
            )
            .await
            .map(|(u, _)| u)
            .unwrap_or_else(|_| url.to_string())
        } else {
            self.wait_for_frame_event("main", start_nav_seq, "load", deadline, ignore_blank)
                .await?
                .0
        };

        let title = self.current_title().await.unwrap_or_default();
        Ok(NavigationOutcome { final_url, title })
    }

    async fn set_content(
        &self,
        html: &str,
        wait_until: &str,
        timeout_ms: u64,
    ) -> Result<(), EngineError> {
        let js_enabled = self.shared.ctx.config.javascript_enabled;
        engine_shared::set_content_via_eval(
            js_enabled,
            html,
            wait_until,
            timeout_ms,
            |script, to_ms| async move {
                self.eval_main_json_with_timeout("main", &script, true, to_ms)
                    .await
            },
            || async {
                self.eval_internal_json_with_timeout("document.readyState", false, 2_000)
                    .await
            },
        )
        .await
    }

    async fn go_back(&self, timeout_ms: u64) -> Result<bool, EngineError> {
        let (tid, _) = self.require_active_target().await?;
        let start_nav_seq = {
            let mut st = self.shared.state.lock().await;
            st.last_provisional_error = None;
            st.active_nav_loader_id = None;
            st.last_document_status = None;
            st.nav_counter
        };
        let deadline = tokio::time::Instant::now() + nav_timeout_duration(timeout_ms);
        match self
            .conn()
            .call_target_with_timeout(
                self.ppid(),
                &tid,
                "Page.goBack",
                None,
                deadline.saturating_duration_since(tokio::time::Instant::now()),
            )
            .await
        {
            Ok(_) => {}
            Err(err) if err.to_string().contains("Failed to go") => return Ok(false),
            Err(err) => return Err(err),
        }
        let (url, cross_doc) = self
            .wait_for_frame_event("main", start_nav_seq, "load", deadline, false)
            .await?;
        Ok(cross_doc && (url.starts_with("http://") || url.starts_with("https://")))
    }

    async fn go_forward(&self, timeout_ms: u64) -> Result<bool, EngineError> {
        let (tid, _) = self.require_active_target().await?;
        let start_nav_seq = {
            let mut st = self.shared.state.lock().await;
            st.last_provisional_error = None;
            st.active_nav_loader_id = None;
            st.last_document_status = None;
            st.nav_counter
        };
        let deadline = tokio::time::Instant::now() + nav_timeout_duration(timeout_ms);
        match self
            .conn()
            .call_target_with_timeout(
                self.ppid(),
                &tid,
                "Page.goForward",
                None,
                deadline.saturating_duration_since(tokio::time::Instant::now()),
            )
            .await
        {
            Ok(_) => {}
            Err(err) if err.to_string().contains("Failed to go") => return Ok(false),
            Err(err) => return Err(err),
        }
        let (url, cross_doc) = self
            .wait_for_frame_event("main", start_nav_seq, "load", deadline, false)
            .await?;
        Ok(cross_doc && (url.starts_with("http://") || url.starts_with("https://")))
    }

    async fn reload(&self, timeout_ms: u64) -> Result<(), EngineError> {
        let (tid, _) = self.require_active_target().await?;
        let start_nav_seq = {
            let mut st = self.shared.state.lock().await;
            st.last_provisional_error = None;
            st.active_nav_loader_id = None;
            st.last_document_status = None;
            st.nav_counter
        };
        let deadline = tokio::time::Instant::now() + nav_timeout_duration(timeout_ms);
        self.conn()
            .call_target_with_timeout(
                self.ppid(),
                &tid,
                "Page.reload",
                None,
                deadline.saturating_duration_since(tokio::time::Instant::now()),
            )
            .await?;
        let _ = self
            .wait_for_frame_event("main", start_nav_seq, "load", deadline, false)
            .await?;
        Ok(())
    }

    async fn set_viewport(&self, viewport: ViewportConfig) -> Result<(), EngineError> {
        self.shared.state.lock().await.viewport = viewport.clone();
        self.shared.apply_viewport_on_proxy(&viewport).await
    }

    async fn set_lifecycle_state(&self, _state: LifecycleState) -> Result<(), EngineError> {
        Ok(())
    }

    async fn current_url(&self) -> Result<String, EngineError> {
        if let Ok(val) = self
            .eval_internal_json_with_timeout("String(window.location.href || '')", false, 3_000)
            .await
        {
            if let Some(s) = val.as_str() {
                if !s.is_empty() {
                    return Ok(s.to_string());
                }
            }
        }
        if let Some((u, _)) = self.committed_url().await {
            return Ok(u);
        }
        Ok(self.shared.state.lock().await.last_url.clone())
    }

    async fn current_title(&self) -> Result<String, EngineError> {
        let val = self
            .eval_internal_json_with_timeout("String(document.title || '')", false, 3_000)
            .await?;
        Ok(val.as_str().unwrap_or_default().to_string())
    }

    async fn eval_json(&self, script: &str, await_promise: bool) -> Result<Value, EngineError> {
        self.eval_main_json_with_timeout("main", script, await_promise, 25_000)
            .await
    }

    async fn eval_internal_json(
        &self,
        script: &str,
        await_promise: bool,
    ) -> Result<Value, EngineError> {
        self.eval_internal_json_with_timeout(script, await_promise, 25_000)
            .await
    }

    async fn add_page_init_script(&self, script: &str) -> Result<(), EngineError> {
        self.shared
            .state
            .lock()
            .await
            .page_init_scripts
            .push(script.to_string());
        self.shared.update_bootstrap_script().await;
        Ok(())
    }

    async fn set_extra_headers(&self, headers: BTreeMap<String, String>) -> Result<(), EngineError> {
        validate_extra_headers(&headers)
            .map_err(|msg| EngineError::coded(ErrorCode::InvalidRequest, msg, false))?;
        self.shared.state.lock().await.page_extra_headers = headers;
        self.shared.update_extra_headers().await;
        Ok(())
    }

    async fn extract_interactive(
        &self,
        full_page: bool,
        max_badges: usize,
    ) -> Result<Vec<InteractiveElementRaw>, EngineError> {
        let expr = build_extract_interactive_stub_js(full_page, max_badges, false);
        let val = self.eval_internal_json(&expr, false).await?;
        serde_json::from_value(val)
            .map_err(|e| EngineError::Internal(format!("failed to decode interactive refs: {e}")))
    }

    async fn check_actionability(
        &self,
        _backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
        role_name: Option<(&str, &str)>,
        text_query: Option<&str>,
        force: bool,
        timeout_ms: u64,
    ) -> Result<ActionPointResult, EngineError> {
        let started = tokio::time::Instant::now();
        let deadline = started + Duration::from_millis(timeout_ms);
        let unstable_grace = Duration::from_millis((timeout_ms / 2).min(750));
        let mut unstable_since: Option<tokio::time::Instant> = None;
        let mut last_result = ActionPointResult::NotFound;
        let js_disabled = !self.shared.ctx.config.javascript_enabled;

        loop {
            let lenient = !force
                && unstable_since.is_some_and(|since| since.elapsed() >= unstable_grace);
            let rem = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .max(Duration::from_millis(100));

            let resolved = self
                .resolve_utility_object_id(fallback_css, role_name, text_query, rem)
                .await;

            match resolved {
                Ok(Some((tid, cid, obj_id))) => {
                    let stub_fut = self.conn().call_target_with_timeout(
                        self.ppid(),
                        &tid,
                        "Runtime.callFunctionOn",
                        Some(json!({
                            "objectId": &obj_id,
                            "functionDeclaration": CHECK_ACTIONABILITY_STUB_FN_JS,
                            "arguments": [
                                { "value": force },
                                { "value": lenient },
                                { "value": js_disabled }
                            ],
                            "awaitPromise": true,
                            "returnByValue": true,
                        })),
                        rem,
                    );
                    let mut res = tokio::select! {
                        biased;
                        r = stub_fut => r,
                        _ = self.wait_context_invalidated(&tid, cid) => {
                            Err(EngineError::coded(
                                ErrorCode::ScriptEvaluationError,
                                "Execution context was destroyed",
                                true,
                            ))
                        }
                    };
                    if let Ok(ref r) = res {
                        if r["result"]["value"].as_str() == Some(LOCATOR_RUNTIME_SENTINEL) {
                            let full_fut = self.conn().call_target_with_timeout(
                                self.ppid(),
                                &tid,
                                "Runtime.callFunctionOn",
                                Some(json!({
                                    "objectId": &obj_id,
                                    "functionDeclaration": CHECK_ACTIONABILITY_FN_JS,
                                    "arguments": [
                                        { "value": force },
                                        { "value": lenient },
                                        { "value": js_disabled }
                                    ],
                                    "awaitPromise": true,
                                    "returnByValue": true,
                                })),
                                rem,
                            );
                            res = tokio::select! {
                                biased;
                                r = full_fut => r,
                                _ = self.wait_context_invalidated(&tid, cid) => {
                                    Err(EngineError::coded(
                                        ErrorCode::ScriptEvaluationError,
                                        "Execution context was destroyed",
                                        true,
                                    ))
                                }
                            };
                        }
                    }
                    self.conn().send_target_fire_and_forget(
                        self.ppid(),
                        &tid,
                        "Runtime.releaseObject",
                        Some(json!({ "objectId": &obj_id })),
                    );
                    match res {
                        Ok(r) => {
                            if let Ok(parsed) = serde_json::from_value::<ActionPointResult>(
                                r["result"]["value"].clone(),
                            ) {
                                if matches!(parsed, ActionPointResult::Ready { .. }) {
                                    return Ok(parsed);
                                }
                                if matches!(parsed, ActionPointResult::NotStable) {
                                    unstable_since.get_or_insert_with(tokio::time::Instant::now);
                                } else {
                                    unstable_since = None;
                                }
                                last_result = parsed;
                            }
                        }
                        Err(err) if err.code() == ErrorCode::SettleTimeout => {
                            last_result = ActionPointResult::NotStable;
                        }
                        Err(err) if Self::is_nav_interrupted(&err) => {
                            let mut st = self.shared.state.lock().await;
                            if let Some(ctxs) = st.contexts_by_target.get_mut(&tid) {
                                ctxs.utility_by_frame.retain(|_, v| *v != cid);
                                ctxs.bootstrapped_utility.remove(&cid);
                            }
                            last_result = ActionPointResult::NotFound;
                        }
                        Err(err) => return Err(err),
                    }
                }
                Ok(None) => {
                    unstable_since = None;
                    let ambiguous = self
                        .eval_internal_json_with_timeout("window.__prAmbiguousTarget | 0", false, 500)
                        .await
                        .ok()
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    if ambiguous > 0 {
                        return Ok(ActionPointResult::Ambiguous {
                            count: ambiguous as u32,
                        });
                    }
                    last_result = ActionPointResult::NotFound;
                }
                Err(err) if Self::is_nav_interrupted(&err) => {
                    last_result = ActionPointResult::NotFound;
                }
                Err(err) => return Err(err),
            }

            if tokio::time::Instant::now() >= deadline {
                return Ok(last_result);
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    async fn mouse_move(&self, x: f64, y: f64) -> Result<(), EngineError> {
        self.mouse_move_steps(x, y, 1).await
    }

    async fn cancel_download(&self, download_id: &str) -> Result<(), EngineError> {
        self.conn()
            .call_browser(
                "Playwright.cancelDownload",
                Some(json!({ "uuid": download_id })),
            )
            .await?;
        Ok(())
    }

    async fn set_modifiers(&self, modifiers: &[String]) -> Result<(), EngineError> {
        let wanted = resolve_modifiers(modifiers)?;
        let current = self.held_modifiers().await;
        for name in &current {
            if !wanted.contains(&name.as_str()) {
                self.key_up(name).await?;
            }
        }
        for name in wanted {
            if !current.iter().any(|c| c == name) {
                self.key_down(name).await?;
            }
        }
        Ok(())
    }

    async fn held_modifiers(&self) -> Vec<String> {
        self.shared.state.lock().await.input.held_modifier_names()
    }

    async fn mouse_move_steps(&self, x: f64, y: f64, steps: u32) -> Result<(), EngineError> {
        let steps = steps.max(1);
        let (sx, sy, buttons, modifiers) = {
            let st = self.shared.state.lock().await;
            (st.input.x, st.input.y, st.input.buttons, st.input.modifiers)
        };
        let button = if buttons & super::input::WK_BTN_LEFT != 0 {
            "left"
        } else if buttons & super::input::WK_BTN_RIGHT != 0 {
            "right"
        } else if buttons & super::input::WK_BTN_MIDDLE != 0 {
            "middle"
        } else {
            "none"
        };
        for i in 1..=steps {
            let frac = f64::from(i) / f64::from(steps);
            let nx = sx + (x - sx) * frac;
            let ny = sy + (y - sy) * frac;
            self.conn()
                .call_page_proxy(
                    self.ppid(),
                    "Input.dispatchMouseEvent",
                    Some(json!({
                        "type": "move",
                        "button": button,
                        "buttons": buttons,
                        "x": nx,
                        "y": ny,
                        "modifiers": modifiers,
                    })),
                )
                .await?;
            let mut st = self.shared.state.lock().await;
            st.input.x = nx;
            st.input.y = ny;
        }
        Ok(())
    }

    async fn mouse_down(&self, button: MouseButton, click_count: u8) -> Result<(), EngineError> {
        let bit = wk_mouse_button_bit(button);
        let (x, y, buttons, modifiers) = {
            let mut st = self.shared.state.lock().await;
            st.input.buttons |= bit;
            (st.input.x, st.input.y, st.input.buttons, st.input.modifiers)
        };
        self.conn()
            .call_page_proxy(
                self.ppid(),
                "Input.dispatchMouseEvent",
                Some(json!({
                    "type": "down",
                    "button": wk_mouse_button_str(button),
                    "buttons": buttons,
                    "x": x,
                    "y": y,
                    "modifiers": modifiers,
                    "clickCount": click_count.max(1),
                })),
            )
            .await?;
        Ok(())
    }

    async fn mouse_up(&self, button: MouseButton, click_count: u8) -> Result<(), EngineError> {
        let bit = wk_mouse_button_bit(button);
        let (x, y, buttons, modifiers) = {
            let mut st = self.shared.state.lock().await;
            st.input.buttons &= !bit;
            (st.input.x, st.input.y, st.input.buttons, st.input.modifiers)
        };
        self.conn()
            .call_page_proxy(
                self.ppid(),
                "Input.dispatchMouseEvent",
                Some(json!({
                    "type": "up",
                    "button": wk_mouse_button_str(button),
                    "buttons": buttons,
                    "x": x,
                    "y": y,
                    "modifiers": modifiers,
                    "clickCount": click_count.max(1),
                })),
            )
            .await?;
        Ok(())
    }

    async fn mouse_wheel(&self, delta_x: f64, delta_y: f64) -> Result<(), EngineError> {
        if self.shared.ctx.config.is_mobile {
            return Err(EngineError::coded(
                ErrorCode::UnsupportedByEngine,
                "Mouse wheel is not supported in mobile WebKit",
                false,
            ));
        }
        let (tid, _) = self.require_active_target().await?;
        let _ = self
            .conn()
            .call_target(self.ppid(), &tid, "Page.updateScrollingState", None)
            .await;
        let _ = self
            .eval_internal_json_with_timeout("new Promise(r => requestAnimationFrame(() => r(true)))", true, 1_000)
            .await;
        let (x, y, modifiers) = {
            let st = self.shared.state.lock().await;
            (st.input.x, st.input.y, st.input.modifiers)
        };
        self.conn()
            .call_page_proxy(
                self.ppid(),
                "Input.dispatchWheelEvent",
                Some(json!({
                    "x": x,
                    "y": y,
                    "deltaX": delta_x,
                    "deltaY": delta_y,
                    "modifiers": modifiers,
                })),
            )
            .await?;
        Ok(())
    }

    async fn mouse_click(
        &self,
        x: f64,
        y: f64,
        button: MouseButton,
        click_count: u8,
    ) -> Result<(), EngineError> {
        self.mouse_move(x, y).await?;
        for count in 1..=click_count.max(1) {
            self.mouse_down(button, count).await?;
            self.mouse_up(button, count).await?;
        }
        Ok(())
    }

    async fn touchscreen_tap(&self, x: f64, y: f64) -> Result<(), EngineError> {
        let modifiers = self.shared.state.lock().await.input.modifiers;
        self.conn()
            .call_page_proxy(
                self.ppid(),
                "Input.dispatchTapEvent",
                Some(json!({
                    "x": x,
                    "y": y,
                    "modifiers": modifiers,
                })),
            )
            .await?;
        Ok(())
    }

    async fn fill_target(
        &self,
        x: f64,
        y: f64,
        backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
        value: &str,
        clear: bool,
    ) -> Result<(), EngineError> {
        self.fill_target_with_force(x, y, backend_node_id, fallback_css, value, clear, false)
            .await
    }

    async fn fill_target_with_force(
        &self,
        x: f64,
        y: f64,
        _backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
        value: &str,
        clear: bool,
        force: bool,
    ) -> Result<(), EngineError> {
        if !force {
            self.mouse_click(x, y, MouseButton::Left, 1).await?;
        }

        let css_json = serde_json::to_string(&fallback_css).unwrap_or_else(|_| "null".into());
        if force || clear {
            let select_js = if clear {
                r#"if (typeof target.select === 'function') target.select();
  else if (target.isContentEditable) {
    const doc = target.ownerDocument || document;
    const win = doc.defaultView || window;
    const r = doc.createRange();
    r.selectNodeContents(target);
    const s = win.getSelection();
    if (s) {
      s.removeAllRanges();
      s.addRange(r);
    }
  }"#
            } else {
                ""
            };
            let prep_js = format!(
                r#"(() => {{
  const css = {css_json};
  {WK_RESOLVE_TARGET_EL_JS}
  const target = el || deepActive();
  if (!target) return false;
  window.__pr_loc_target = target;
  target.focus();
  {select_js}
  return true;
}})()"#
            );
            let _ = self.eval_internal_json(&prep_js, false).await;
            if clear && value.is_empty() {
                self.key_press("Backspace").await?;
            }
        }

        if !value.is_empty() {
            self.insert_text(value).await?;
        }

        let val_json = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into());
        let settle_js = format!(
            r#"(() => {{
  const css = {css_json};
  const expected = {val_json};
  {WK_RESOLVE_TARGET_EL_JS}
  const target = el || deepActive();
  if (!target) return;
  if ('value' in target && target.value !== expected && !target.isContentEditable) {{
    const win = target.ownerDocument?.defaultView || window;
    const proto = target.tagName === 'TEXTAREA'
      ? win.HTMLTextAreaElement.prototype
      : win.HTMLInputElement.prototype;
    const desc = Object.getOwnPropertyDescriptor(proto, 'value');
    if (desc && desc.set) desc.set.call(target, expected);
    else target.value = expected;
    target.dispatchEvent(new win.Event('input', {{ bubbles: true }}));
    target.dispatchEvent(new win.Event('change', {{ bubbles: true }}));
    return;
  }}
  const win = target.ownerDocument?.defaultView || window;
  target.dispatchEvent(new win.Event('change', {{ bubbles: true }}));
}})()"#
        );
        let _ = self.eval_internal_json(&settle_js, false).await;
        Ok(())
    }

    async fn type_text(&self, text: &str, delay_ms: u64) -> Result<(), EngineError> {
        for ch in text.chars() {
            let s = ch.to_string();
            if ch.is_ascii() {
                self.key_press(&s).await?;
            } else {
                self.insert_text(&s).await?;
            }
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
        }
        Ok(())
    }

    async fn key_press(&self, key_chord: &str) -> Result<(), EngineError> {
        let parsed = parse_key_chord(key_chord);
        if parsed.has_unknown_modifier {
            return Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                format!("Unknown modifier in key chord '{key_chord}'"),
                false,
            ));
        }
        let chord_mods = cdp_mods_to_wk_mods(parsed.modifiers);
        let prev_mods = self.shared.state.lock().await.input.modifiers;
        let combined_mods = prev_mods | chord_mods;
        let desc = map_wk_key_descriptor(parsed.key);

        let mut down = json!({
            "type": "keyDown",
            "modifiers": combined_mods,
            "windowsVirtualKeyCode": desc.key_code,
            "code": desc.code,
            "key": desc.key,
            "autoRepeat": false,
            "isKeypad": desc.is_keypad,
        });
        if let Some(ref txt) = desc.text {
            // Suppress text insertion when Control/Alt/Meta is held.
            if combined_mods & (super::input::WK_MOD_CONTROL | super::input::WK_MOD_ALT | super::input::WK_MOD_META) == 0 {
                down["text"] = json!(txt);
                down["unmodifiedText"] = json!(txt);
            }
        }
        self.conn()
            .call_page_proxy(self.ppid(), "Input.dispatchKeyEvent", Some(down))
            .await?;
        self.conn()
            .call_page_proxy(
                self.ppid(),
                "Input.dispatchKeyEvent",
                Some(json!({
                    "type": "keyUp",
                    "modifiers": prev_mods,
                    "key": desc.key,
                    "windowsVirtualKeyCode": desc.key_code,
                    "code": desc.code,
                    "isKeypad": desc.is_keypad,
                })),
            )
            .await?;
        Ok(())
    }

    async fn key_down(&self, key: &str) -> Result<(), EngineError> {
        let mod_bit = wk_modifier_bit_for_token(key);
        let modifiers = {
            let mut st = self.shared.state.lock().await;
            st.input.modifiers |= mod_bit;
            st.input.modifiers
        };
        let desc = map_wk_key_descriptor(key);
        let mut params = json!({
            "type": "keyDown",
            "modifiers": modifiers,
            "windowsVirtualKeyCode": desc.key_code,
            "code": desc.code,
            "key": desc.key,
            "autoRepeat": false,
            "isKeypad": desc.is_keypad,
        });
        if let Some(ref txt) = desc.text {
            if modifiers & (super::input::WK_MOD_CONTROL | super::input::WK_MOD_ALT | super::input::WK_MOD_META) == 0 {
                params["text"] = json!(txt);
                params["unmodifiedText"] = json!(txt);
            }
        }
        self.conn()
            .call_page_proxy(self.ppid(), "Input.dispatchKeyEvent", Some(params))
            .await?;
        Ok(())
    }

    async fn key_up(&self, key: &str) -> Result<(), EngineError> {
        let mod_bit = wk_modifier_bit_for_token(key);
        let modifiers = {
            let mut st = self.shared.state.lock().await;
            st.input.modifiers &= !mod_bit;
            st.input.modifiers
        };
        let desc = map_wk_key_descriptor(key);
        self.conn()
            .call_page_proxy(
                self.ppid(),
                "Input.dispatchKeyEvent",
                Some(json!({
                    "type": "keyUp",
                    "modifiers": modifiers,
                    "key": desc.key,
                    "windowsVirtualKeyCode": desc.key_code,
                    "code": desc.code,
                    "isKeypad": desc.is_keypad,
                })),
            )
            .await?;
        Ok(())
    }

    async fn insert_text(&self, text: &str) -> Result<(), EngineError> {
        let (tid, _) = self.require_active_target().await?;
        self.conn()
            .call_target(
                self.ppid(),
                &tid,
                "Page.insertText",
                Some(json!({ "text": text })),
            )
            .await?;
        Ok(())
    }

    async fn select_options(
        &self,
        _backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
        specs: &[SelectOptionSpec],
        fallback_values: &[String],
    ) -> Result<Vec<String>, EngineError> {
        let css_json = serde_json::to_string(&fallback_css).unwrap_or_else(|_| "null".into());
        let specs_json = serde_json::to_string(specs).unwrap_or_else(|_| "[]".into());
        let fallback_json = serde_json::to_string(fallback_values).unwrap_or_else(|_| "[]".into());
        let js = format!(
            r#"(() => {{
  const css = {css_json};
  {WK_RESOLVE_TARGET_EL_JS}
  if (!el) return {{ err: 'select element not found' }};
  try {{
    const selected = ({SELECT_OPTIONS_FN_JS}).call(el, {specs_json}, {fallback_json});
    return {{ ok: true, selected }};
  }} catch (e) {{
    return {{ err: e?.message || String(e) }};
  }}
}})()"#
        );
        let res = self.eval_internal_json(&js, false).await?;
        if res["ok"].as_bool().unwrap_or(false) {
            Ok(serde_json::from_value(res["selected"].clone()).unwrap_or_default())
        } else {
            let msg = res["err"].as_str().unwrap_or("select element not found");
            Err(EngineError::coded(ErrorCode::ElementNotFound, msg, false))
        }
    }

    async fn set_checked(
        &self,
        x: f64,
        y: f64,
        _backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
        checked: bool,
    ) -> Result<(), EngineError> {
        let css_json = serde_json::to_string(&fallback_css).unwrap_or_else(|_| "null".into());
        let js = format!(
            r#"(() => {{
  const css = {css_json};
  {WK_RESOLVE_TARGET_EL_JS}
  window.__pr_check_target = el || null;
  if (!el) return null;
  if (typeof el.checked === 'boolean') return el.checked;
  return el.getAttribute('aria-checked') === 'true';
}})()"#
        );
        const READ_KEPT: &str = r#"(() => {
  const el = window.__pr_check_target;
  if (!el) return null;
  const v = (typeof el.checked === 'boolean') ? el.checked : el.getAttribute('aria-checked') === 'true';
  return { checked: v, connected: !!el.isConnected };
})()"#;
        let cur = self.eval_internal_json(&js, false).await?;
        if cur.is_null() {
            return Err(EngineError::coded(
                ErrorCode::ElementNotFound,
                "checkbox/switch element not found",
                true,
            ));
        }
        if cur.as_bool().unwrap_or(false) == checked {
            return Ok(());
        }
        let mut detached = false;
        for _ in 0..2 {
            self.mouse_click(x, y, MouseButton::Left, 1).await?;
            for _ in 0..20 {
                let now = self.eval_internal_json(READ_KEPT, false).await?;
                if now.get("checked").and_then(|v| v.as_bool()) == Some(checked) {
                    return Ok(());
                }
                let still_there = now
                    .get("connected")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if !still_there {
                    detached = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            if detached {
                break;
            }
        }
        if detached {
            return Err(EngineError::coded(
                ErrorCode::ElementNotFound,
                "checkbox/switch element detached before state changed",
                true,
            ));
        }
        Err(EngineError::coded(
            ErrorCode::ElementObscured,
            "Clicking the checkbox did not change its state",
            true,
        ))
    }

    async fn set_input_files(
        &self,
        _backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
        files: Vec<PathBuf>,
    ) -> Result<(), EngineError> {
        let paths = canonicalize_regular_input_files(files)?;

        let Some((tid, _cid, object_id)) = self
            .resolve_utility_object_id(fallback_css, None, None, Duration::from_secs(5))
            .await?
        else {
            return Err(EngineError::coded(
                ErrorCode::ElementNotFound,
                "file input element not found",
                false,
            ));
        };

        let res = async {
            if !paths.is_empty() {
                self.conn()
                    .call_browser(
                        "Playwright.grantFileReadAccess",
                        Some(json!({
                            "pageProxyId": self.ppid(),
                            "paths": &paths,
                        })),
                    )
                    .await?;
            }
            self.conn()
                .call_target(
                    self.ppid(),
                    &tid,
                    "DOM.setInputFiles",
                    Some(json!({
                        "objectId": &object_id,
                        "paths": &paths,
                    })),
                )
                .await?;
            Ok::<(), EngineError>(())
        }
        .await;

        self.conn().send_target_fire_and_forget(
            self.ppid(),
            &tid,
            "Runtime.releaseObject",
            Some(json!({ "objectId": &object_id })),
        );
        res
    }

    async fn capture_frame(&self, opts: CaptureOptions) -> Result<CapturedFrame, EngineError> {
        let (tid, _) = self.require_active_target().await?;
        let vp = self.shared.state.lock().await.viewport.clone();
        let dpr = if vp.device_scale_factor > 0.0 {
            vp.device_scale_factor
        } else {
            1.0
        };

        let (css_width, css_height, coord_system) = if opts.full_page {
            let _ = self
                .eval_internal_json_with_timeout(FULL_PAGE_PRESCROLL_JS, true, 5_000)
                .await;
            let dims = self
                .eval_internal_json_with_timeout(
                    "({ w: Math.max(document.documentElement?.scrollWidth || 0, window.innerWidth || 0), h: Math.max(document.documentElement?.scrollHeight || 0, window.innerHeight || 0) })",
                    false,
                    3_000,
                )
                .await?;
            let w = dims["w"].as_f64().unwrap_or(f64::from(vp.width)).max(1.0);
            let h = dims["h"].as_f64().unwrap_or(f64::from(vp.height)).max(1.0);
            (w, h, "Page")
        } else {
            (f64::from(vp.width.max(1)), f64::from(vp.height.max(1)), "Viewport")
        };

        // Linux WebKit Cairo/Skia surface guard (`wkPage.js` validateScreenshotDimension).
        if (css_width * dpr).ceil() > MAX_LINUX_SCREENSHOT_DIM
            || (css_height * dpr).ceil() > MAX_LINUX_SCREENSHOT_DIM
        {
            return Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                "Cannot take screenshot larger than 32767 pixels on any dimension",
                false,
            ));
        }

        if opts.omit_background {
            let _ = self
                .conn()
                .call_target(
                    self.ppid(),
                    &tid,
                    "Page.setDefaultBackgroundColorOverride",
                    Some(json!({ "color": { "r": 0, "g": 0, "b": 0, "a": 0 } })),
                )
                .await;
        }

        let snap_res = self
            .conn()
            .call_target_with_timeout(
                self.ppid(),
                &tid,
                "Page.snapshotRect",
                Some(json!({
                    "x": 0,
                    "y": 0,
                    "width": css_width.ceil() as u32,
                    "height": css_height.ceil() as u32,
                    "coordinateSystem": coord_system,
                    "omitDeviceScaleFactor": false,
                })),
                Duration::from_secs(30),
            )
            .await;

        if opts.omit_background {
            let _ = self
                .conn()
                .call_target(
                    self.ppid(),
                    &tid,
                    "Page.setDefaultBackgroundColorOverride",
                    Some(json!({})),
                )
                .await;
        }

        let snap = snap_res?;
        let data_url = snap["dataURL"].as_str().ok_or_else(|| {
            EngineError::Internal("Page.snapshotRect returned no dataURL".into())
        })?;
        let b64 = data_url
            .strip_prefix("data:image/png;base64,")
            .unwrap_or(data_url);
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| EngineError::Internal(format!("invalid WebKit snapshot base64: {e}")))?;

        let css_w_u32 = css_width.ceil() as u32;
        let css_h_u32 = css_height.ceil() as u32;
        let (width, height) = parse_png_dimensions(&bytes).unwrap_or((css_w_u32, css_h_u32));

        Ok(CapturedFrame::Png {
            bytes,
            width,
            height,
            css_width: css_w_u32,
            css_height: css_h_u32,
        })
    }

    async fn start_screencast(
        &self,
        max_width: u32,
        max_height: u32,
        _quality: u8,
    ) -> Result<Option<mpsc::Receiver<ScreencastFrame>>, EngineError> {
        let (tx, rx) = mpsc::channel(16);
        let res = self
            .conn()
            .call_page_proxy(
                self.ppid(),
                "Screencast.startScreencast",
                Some(json!({
                    "width": max_width.max(1),
                    "height": max_height.max(1),
                    "toolbarHeight": 0,
                })),
            )
            .await?;
        let generation = res["generation"].as_u64().unwrap_or(1);
        {
            let mut st = self.shared.state.lock().await;
            st.screencast_generation = generation;
            st.screencast_tx = Some(tx);
        }
        Ok(Some(rx))
    }

    async fn stop_screencast(&self) -> Result<(), EngineError> {
        self.shared.state.lock().await.screencast_tx = None;
        let _ = self
            .conn()
            .call_page_proxy(self.ppid(), "Screencast.stopScreencast", None)
            .await;
        Ok(())
    }

    async fn wait_for_raf(&self, count: u8) -> Result<(), EngineError> {
        engine_shared::wait_for_raf_via_page(
            self,
            self.shared.ctx.config.javascript_enabled,
            count,
        )
        .await
    }

    async fn settle_probe(
        &self,
        ignore_patterns: &[String],
    ) -> Result<SettleStateSnapshot, EngineError> {
        let globset = WK_SETTLE_GLOB_CACHE.get_or_build(ignore_patterns, build_ignore_globset);

        let (tracked_in_flight, pending_descriptions) = {
            let st = self.shared.state.lock().await;
            let mut descs = Vec::new();
            for req in st.network.in_flight.values() {
                if req.resource_type == "websocket" || req.resource_type == "eventsource" {
                    continue;
                }
                if !globset.is_empty() && globset.is_match(&req.url) {
                    continue;
                }
                descs.push(format!("{} {}", req.method, req.url));
            }
            (descs.len(), descs)
        };

        let val = self
            .eval_internal_json_with_timeout(SETTLE_PROBE_JS, false, 2_000)
            .await
            .unwrap_or_else(|_| json!({ "last": 0.0, "now": 1000.0, "anims": 0 }));

        Ok(SettleStateSnapshot {
            tracked_in_flight,
            last_dom_mutation_ms: val["last"].as_f64().unwrap_or(0.0),
            now_ms: val["now"].as_f64().unwrap_or(1000.0),
            pending_descriptions,
            finite_animations_running: val["anims"].as_u64().unwrap_or(0) as usize,
        })
    }

    fn subscribe_events(&self) -> broadcast::Receiver<EngineRawEvent> {
        self.shared.events_tx.subscribe()
    }

    async fn committed_url(&self) -> Option<(String, u64)> {
        self.conn().committed_url(self.ppid())
    }

    fn navigation_signals(&self) -> Box<dyn NavigationSignals + '_> {
        Box::new(LinuxWebKitNavigationSignals {
            page: self,
            rx: self.shared.events_tx.subscribe(),
            dialogs: self.shared.events_tx.subscribe(),
        })
    }

    async fn guard_hit_target(&self) -> Result<Option<Box<dyn HitGuard + '_>>, EngineError> {
        let dialogs = self.shared.events_tx.subscribe();
        let installed = self
            .eval_internal_json_with_timeout(HIT_GUARD_INSTALL_JS, false, 2_000)
            .await?;
        if installed.as_str() != Some("installed") {
            return Ok(None);
        }
        Ok(Some(Box::new(LinuxWebKitHitGuard {
            page: self,
            dialogs,
        })))
    }

    async fn target_is_secret(
        &self,
        _backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
    ) -> Result<bool, EngineError> {
        let css_json = serde_json::to_string(&fallback_css).unwrap_or_else(|_| "null".into());
        let js = format!(
            r#"(() => {{
  const css = {css_json};
  {WK_RESOLVE_TARGET_EL_JS}
  if (!el) return false;
  return ({SECRET_FIELD_FN_JS}).call(el);
}})()"#
        );
        let val = self.eval_internal_json(&js, false).await?;
        Ok(val.as_bool().unwrap_or(true))
    }

    async fn document_http_status(&self) -> Option<u16> {
        self.shared.state.lock().await.last_document_status
    }

    async fn response_body(&self, request_id: &str) -> Result<(String, bool), EngineError> {
        let (tid, wire_request_id) = {
            let st = self.shared.state.lock().await;
            st.network
                .lookup_response_target(request_id)
                .or_else(|| {
                    st.active_target_id
                        .clone()
                        .map(|tid| (tid, request_id.to_string()))
                })
        }
        .ok_or_else(|| {
            EngineError::coded(
                ErrorCode::InvalidRequest,
                format!("response body unavailable for request '{request_id}'"),
                false,
            )
        })?;

        let res = self
            .conn()
            .call_target(
                self.ppid(),
                &tid,
                "Network.getResponseBody",
                Some(json!({ "requestId": wire_request_id })),
            )
            .await?;
        let body = res["body"].as_str().unwrap_or_default().to_string();
        let is_base64 = res["base64Encoded"].as_bool().unwrap_or(false);
        let decoded_len = if is_base64 {
            base64_decoded_len(&body)
        } else {
            body.len()
        };
        if decoded_len > MAX_RESPONSE_BODY_BYTES {
            return Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                "response body is too large to keep (> 8 MB)",
                false,
            ));
        }
        Ok((body, is_base64))
    }

    async fn emulate_media(
        &self,
        media: Option<&str>,
        color_scheme: Option<&str>,
        reduced_motion: Option<&str>,
        forced_colors: Option<&str>,
        contrast: Option<&str>,
    ) -> Result<(), EngineError> {
        let (state_copy, targets) = {
            let mut st = self.shared.state.lock().await;
            st.media_emulation
                .apply(media, color_scheme, reduced_motion, forced_colors, contrast);
            (st.media_emulation.clone(), st.all_live_targets())
        };
        for tid in targets {
            self.shared.apply_media_to_target(&tid, &state_copy).await;
        }
        Ok(())
    }

    async fn apply_emulation(
        &self,
        color_scheme: Option<&str>,
        locale: Option<&str>,
        timezone_id: Option<&str>,
    ) -> Result<(), EngineError> {
        if let Some(loc) = locale {
            if loc.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
                return Err(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    "invalid locale: must not contain CR, LF, or NUL characters",
                    false,
                ));
            }
        }
        if let Some(cs) = color_scheme {
            self.emulate_media(None, Some(cs), None, None, None).await?;
        }
        if let Some(loc) = locale {
            *self.shared.ctx.locale.lock().await = Some(loc.to_string());
            self.conn()
                .call_browser(
                    "Playwright.setLanguages",
                    Some(json!({
                        "browserContextId": &self.shared.ctx.browser_context_id,
                        "languages": [loc],
                    })),
                )
                .await?;
            for page in self.shared.ctx.live_pages().await {
                page.update_extra_headers().await;
            }
        }
        if let Some(tz) = timezone_id {
            let live_pages = self.shared.ctx.live_pages().await;
            for page in &live_pages {
                let targets = page.state.lock().await.all_live_targets();
                for tid in targets {
                    self.conn()
                        .call_target(
                            &page.page_proxy_id,
                            &tid,
                            "Page.setTimeZone",
                            Some(json!({ "timeZone": tz })),
                        )
                        .await
                        .map_err(|err| {
                            if err.code() == ErrorCode::InvalidRequest {
                                EngineError::coded(
                                    ErrorCode::InvalidRequest,
                                    format!("Invalid timezone ID: {tz}"),
                                    false,
                                )
                            } else {
                                err
                            }
                        })?;
                }
            }
            *self.shared.ctx.timezone_id.lock().await = Some(tz.to_string());
        }
        if locale.is_some() || timezone_id.is_some() {
            let cur_locale = self.shared.ctx.locale.lock().await.clone();
            let cur_tz = self.shared.ctx.timezone_id.lock().await.clone();
            let shim = fill_emulation_shim(
                EMULATION_SHIM_JS,
                cur_locale.as_deref(),
                cur_tz.as_deref(),
            );
            let live_pages = self.shared.ctx.live_pages().await;
            for page in &live_pages {
                page.update_bootstrap_script().await;
            }
            let main_ctxs: Vec<(String, String, i64)> = {
                let mut list = Vec::new();
                for page in &live_pages {
                    let st = page.state.lock().await;
                    for tid in st.all_live_targets() {
                        if let Some(ctxs) = st.contexts_by_target.get(&tid) {
                            for &cid in ctxs.main_by_frame.values() {
                                list.push((page.page_proxy_id.clone(), tid.clone(), cid));
                            }
                        }
                    }
                }
                list
            };
            for (ppid, tid, cid) in main_ctxs {
                let _ = self
                    .conn()
                    .call_target_with_timeout(
                        &ppid,
                        &tid,
                        "Runtime.evaluate",
                        Some(json!({
                            "expression": &shim,
                            "contextId": cid,
                            "returnByValue": true,
                        })),
                        Duration::from_secs(3),
                    )
                    .await;
            }
        }
        Ok(())
    }

    async fn resolve_strict_locator_for_action(
        &self,
        chain: &LocatorChain,
        mode: LocatorMode,
        timeout_ms: u64,
        position: Option<(f64, f64)>,
    ) -> Result<ActionPointResult, EngineError> {
        let js_enabled = self.shared.ctx.config.javascript_enabled;
        let val = if !js_enabled {
            match engine_shared::poll_strict_locator_js_disabled(
                chain,
                mode,
                timeout_ms,
                position,
                Self::is_nav_interrupted,
                |script| async move {
                    self.eval_internal_json_with_timeout(&script, true, 5_000)
                        .await
                },
            )
            .await?
            {
                Some(v) => v,
                None => return Ok(ActionPointResult::NotFound),
            }
        } else {
            match self
                .eval_internal_with_nav_retry(timeout_ms, |rem| {
                    build_resolve_strict_locator_js(chain, mode, rem, position)
                })
                .await
            {
                Ok(v) => v,
                Err(err) if Self::is_nav_interrupted(&err) => {
                    return Ok(ActionPointResult::NotFound);
                }
                Err(err) => return Err(err),
            }
        };
        engine_shared::parse_strict_locator_action_value(&val, || async { None }).await
    }

    async fn query_locator(
        &self,
        chain: Option<&LocatorChain>,
        query: &LocatorQueryKind,
        timeout_ms: u64,
    ) -> Result<Value, EngineError> {
        let user_main_world = matches!(
            query,
            LocatorQueryKind::Evaluate { .. } | LocatorQueryKind::EvaluateAll { .. }
        );
        let js_enabled = self.shared.ctx.config.javascript_enabled;
        let eval_res = if !js_enabled {
            engine_shared::poll_query_locator_js_disabled(
                chain,
                query,
                timeout_ms,
                Self::is_nav_interrupted,
                |script| async move {
                    if user_main_world {
                        self.eval_main_json_with_timeout("main", &script, true, 5_000)
                            .await
                    } else {
                        self.eval_internal_json_with_timeout(&script, true, 5_000)
                            .await
                    }
                },
            )
            .await
        } else if user_main_world {
            self.eval_main_with_nav_retry(timeout_ms, |rem| {
                build_query_locator_js(chain, query, rem)
            })
            .await
        } else {
            self.eval_internal_with_nav_retry(timeout_ms, |rem| {
                build_query_locator_js(chain, query, rem)
            })
            .await
        };
        let val = match eval_res {
            Ok(v) => v,
            Err(err) if Self::is_nav_interrupted(&err) => {
                return engine_shared::locator_query_nav_interrupted(query, err);
            }
            Err(err) => return Err(err),
        };
        engine_shared::parse_locator_query_value(query, val)
    }

    async fn eval_locator_assertion(
        &self,
        chain: &LocatorChain,
        assertion: &LocatorAssertionKind,
        negate: bool,
        timeout_ms: u64,
    ) -> Result<AssertionOutcome, EngineError> {
        if !self.shared.ctx.config.javascript_enabled {
            return engine_shared::poll_locator_assertion_js_disabled(
                chain,
                assertion,
                negate,
                timeout_ms,
                Self::is_nav_interrupted,
                |script| async move {
                    self.eval_internal_json_with_timeout(&script, true, 5_000)
                        .await
                },
            )
            .await;
        }
        let val = match self
            .eval_internal_with_nav_retry(timeout_ms, |rem| {
                build_assert_locator_js(chain, assertion, negate, rem)
            })
            .await
        {
            Ok(v) => v,
            Err(err) if Self::is_nav_interrupted(&err) => {
                return Ok(AssertionOutcome {
                    passed: false,
                    strict_violation: false,
                    message: format!("locator assertion timed out across navigation: {err}"),
                    expected: None,
                    actual: None,
                });
            }
            Err(err) => return Err(err),
        };
        Ok(engine_shared::parse_assertion_outcome(&val))
    }

    async fn eval_page_assertion(
        &self,
        assertion: &PageAssertionKind,
        negate: bool,
        timeout_ms: u64,
    ) -> Result<AssertionOutcome, EngineError> {
        engine_shared::eval_page_assertion_loop(
            assertion,
            negate,
            timeout_ms,
            |script| async move { self.eval_internal_json(&script, false).await },
            |rs_is_loading| async move { Ok(rs_is_loading) },
            || async {
                match assertion {
                    PageAssertionKind::ToHaveUrl { .. } => self.current_url().await.ok(),
                    PageAssertionKind::ToHaveTitle { .. } => self.current_title().await.ok(),
                }
            },
        )
        .await
    }

    async fn extract_resilient_ts_locator(
        &self,
        _backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
    ) -> Result<Option<String>, EngineError> {
        let Some((tid, _cid, obj_id)) = self
            .resolve_utility_object_id(fallback_css, None, None, Duration::from_secs(3))
            .await?
        else {
            return Ok(None);
        };
        let fallback_arg = fallback_css.map(|s| json!(s)).unwrap_or(Value::Null);
        let mut res = self
            .conn()
            .call_target_with_timeout(
                self.ppid(),
                &tid,
                "Runtime.callFunctionOn",
                Some(json!({
                    "objectId": &obj_id,
                    "functionDeclaration": EXTRACT_RESILIENT_SELECTOR_STUB_FN_JS,
                    "arguments": [{ "value": &fallback_arg }],
                    "returnByValue": true,
                })),
                Duration::from_secs(3),
            )
            .await;
        if let Ok(ref r) = res {
            if r["result"]["value"].as_str() == Some(LOCATOR_RUNTIME_SENTINEL) {
                res = self
                    .conn()
                    .call_target_with_timeout(
                        self.ppid(),
                        &tid,
                        "Runtime.callFunctionOn",
                        Some(json!({
                            "objectId": &obj_id,
                            "functionDeclaration": extract_resilient_selector_fn_js(),
                            "arguments": [{ "value": &fallback_arg }],
                            "returnByValue": true,
                        })),
                        Duration::from_secs(3),
                    )
                    .await;
            }
        }
        self.conn().send_target_fire_and_forget(
            self.ppid(),
            &tid,
            "Runtime.releaseObject",
            Some(json!({ "objectId": &obj_id })),
        );
        Ok(res
            .ok()
            .and_then(|r| r["result"]["value"].as_str().map(ToString::to_string)))
    }

    async fn set_fetch_patterns(&self, patterns: Vec<String>) -> Result<(), EngineError> {
        let matcher = GlobSetMatcher::from_patterns(&patterns)
            .map_err(|e| EngineError::coded(ErrorCode::InvalidRequest, e.to_string(), false))?;
        let routes_enabled = !patterns.is_empty();
        let http_creds = self.shared.ctx.http_credentials.lock().await.clone();
        let effective_enabled =
            routes_enabled || http_credentials_needs_origin_interception(http_creds.as_ref());
        let (targets, drained_intercepts, drained_started) = {
            let mut st = self.shared.state.lock().await;
            st.network.route_patterns = patterns;
            st.network.route_matcher = matcher;
            let mut started_evs = Vec::new();
            let mut drained: Vec<(PendingIntercept, Option<BTreeMap<String, String>>)> = Vec::new();
            if !routes_enabled {
                st.network.intercept_queue.clear();
                let items = st
                    .network
                    .pending_intercepts
                    .drain()
                    .map(|(_, v)| v)
                    .collect::<Vec<_>>();
                for pending in items {
                    let mut auth_headers = None;
                    if let Some(tracked) = st.network.in_flight.get_mut(&pending.request_id) {
                        if let Some(auth_val) = origin_scoped_always_auth_header_for(
                            http_creds.as_ref(),
                            &tracked.url,
                        ) {
                            if !tracked
                                .request_headers
                                .keys()
                                .any(|k| k.eq_ignore_ascii_case("authorization"))
                            {
                                let mut hdrs = tracked.request_headers.clone();
                                hdrs.insert("Authorization".to_string(), auth_val.clone());
                                tracked
                                    .request_headers
                                    .insert("authorization".to_string(), auth_val);
                                auth_headers = Some(hdrs);
                            }
                        }
                        started_evs.push(build_request_started_event(tracked));
                    }
                    drained.push((pending, auth_headers));
                }
            }
            (st.all_live_targets(), drained, started_evs)
        };
        for telem in drained_started {
            let _ = self
                .shared
                .events_tx
                .send(EngineRawEvent::Telemetry(telem));
        }
        for (pending, auth_headers) in drained_intercepts {
            let mut params = json!({ "requestId": pending.request_id });
            if let Some(hdrs) = auth_headers {
                params["headers"] = json!(hdrs);
            }
            self.conn().send_target_fire_and_forget(
                self.ppid(),
                &pending.target_id,
                "Network.interceptWithRequest",
                Some(params),
            );
        }
        for tid in targets {
            apply_interception_state(self.conn(), self.ppid(), &tid, effective_enabled).await;
        }
        Ok(())
    }

    async fn poll_route_intercept(
        &self,
        timeout_ms: u64,
    ) -> Result<Option<InterceptedRequestPayload>, EngineError> {
        Ok(self
            .poll_queue(timeout_ms, &self.shared.route_notify, |st| {
                st.network.intercept_queue.pop_front()
            })
            .await)
    }

    async fn resolve_route_intercept(
        &self,
        intercept_id: &str,
        mut resolution: RouteResolution,
    ) -> Result<(), EngineError> {
        validate_route_resolution(&resolution)?;
        let http_creds = self.shared.ctx.http_credentials.lock().await.clone();
        let (pending, started_ev) = {
            let mut st = self.shared.state.lock().await;
            let pending = st.network.pending_intercepts.remove(intercept_id);
            let started = pending
                .as_ref()
                .and_then(|p| st.network.in_flight.get_mut(&p.request_id))
                .map(|tracked| {
                    if let RouteResolution::Continue {
                        ref url,
                        ref method,
                        ref mut headers,
                        ref post_data_base64,
                    } = resolution
                    {
                        let target_url = url.as_deref().unwrap_or(tracked.url.as_str());
                        if let Some(auth_val) =
                            origin_scoped_always_auth_header_for(http_creds.as_ref(), target_url)
                        {
                            match headers {
                                Some(hdrs) => {
                                    if !hdrs
                                        .keys()
                                        .any(|k| k.eq_ignore_ascii_case("authorization"))
                                    {
                                        hdrs.insert("Authorization".to_string(), auth_val);
                                    }
                                }
                                None => {
                                    if !tracked
                                        .request_headers
                                        .keys()
                                        .any(|k| k.eq_ignore_ascii_case("authorization"))
                                    {
                                        let mut hdrs = tracked.request_headers.clone();
                                        hdrs.insert("Authorization".to_string(), auth_val);
                                        *headers = Some(hdrs);
                                    }
                                }
                            }
                        }
                        if let Some(u) = url {
                            tracked.url = u.clone();
                        }
                        if let Some(m) = method {
                            tracked.method = m.clone();
                        }
                        if let Some(hdrs) = headers {
                            tracked.request_headers = hdrs
                                .iter()
                                .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
                                .collect();
                        }
                        if let Some(b64) = post_data_base64 {
                            tracked.post_data = decode_wk_post_data(&json!(b64));
                        }
                    }
                    build_request_started_event(tracked)
                });
            (pending, started)
        };
        let Some(p) = pending else {
            return Ok(());
        };
        if let Some(telem) = started_ev {
            let _ = self
                .shared
                .events_tx
                .send(EngineRawEvent::Telemetry(telem));
        }
        resolve_wk_intercept(
            self.conn(),
            self.ppid(),
            &p.target_id,
            &p.request_id,
            resolution,
        )
        .await
    }

    async fn mouse_drag(
        &self,
        sx: f64,
        sy: f64,
        tx: f64,
        ty: f64,
        steps: u8,
    ) -> Result<(), EngineError> {
        self.mouse_move(sx, sy).await?;
        self.mouse_down(MouseButton::Left, 1).await?;
        self.mouse_move_steps(tx, ty, u32::from(steps.max(1)))
            .await?;
        self.mouse_up(MouseButton::Left, 1).await?;
        Ok(())
    }

    async fn set_dialog_interception(&self, enabled: bool) -> Result<(), EngineError> {
        let drained_count = {
            let mut st = self.shared.state.lock().await;
            st.intercept_dialogs = enabled;
            if !enabled {
                st.dialog_queue.clear();
                st.pending_dialogs.drain().count()
            } else {
                0
            }
        };
        for _ in 0..drained_count {
            let _ = self
                .conn()
                .call_page_proxy(
                    self.ppid(),
                    "Dialog.handleJavaScriptDialog",
                    Some(json!({ "accept": false })),
                )
                .await;
        }
        Ok(())
    }

    async fn poll_dialog(
        &self,
        timeout_ms: u64,
    ) -> Result<Option<InterceptedDialogPayload>, EngineError> {
        Ok(self
            .poll_queue(timeout_ms, &self.shared.dialog_notify, |st| {
                st.dialog_queue.pop_front()
            })
            .await)
    }

    async fn resolve_dialog(
        &self,
        dialog_id: &str,
        accept: bool,
        prompt_text: Option<&str>,
    ) -> Result<(), EngineError> {
        let Some(pending) = self
            .shared
            .state
            .lock()
            .await
            .pending_dialogs
            .remove(dialog_id)
        else {
            return Ok(());
        };
        let mut params = json!({ "accept": accept });
        if let Some(txt) = prompt_text {
            params["promptText"] = json!(txt);
        }
        let _ = self
            .conn()
            .call_page_proxy(self.ppid(), "Dialog.handleJavaScriptDialog", Some(params))
            .await;
        if pending.dialog_type == "beforeunload" && !accept {
            let _ = self
                .shared
                .events_tx
                .send(EngineRawEvent::MainFrameNavigationEnded);
        }
        Ok(())
    }

    async fn set_file_chooser_interception(&self, enabled: bool) -> Result<(), EngineError> {
        let (targets, drained_choosers) = {
            let mut st = self.shared.state.lock().await;
            st.intercept_file_chooser = enabled;
            let drained = if !enabled {
                st.file_chooser_queue.clear();
                st.file_choosers.drain().map(|(_, v)| v).collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            (st.all_live_targets(), drained)
        };
        for fc in drained_choosers {
            self.conn().send_target_fire_and_forget(
                self.ppid(),
                &fc.target_id,
                "Runtime.releaseObject",
                Some(json!({ "objectId": fc.object_id })),
            );
        }
        for tid in targets {
            let _ = self
                .conn()
                .call_target(
                    self.ppid(),
                    &tid,
                    "Page.setInterceptFileChooserDialog",
                    Some(json!({ "enabled": enabled })),
                )
                .await;
        }
        Ok(())
    }

    async fn poll_file_chooser(
        &self,
        timeout_ms: u64,
    ) -> Result<Option<InterceptedFileChooserPayload>, EngineError> {
        Ok(self
            .poll_queue(timeout_ms, &self.shared.file_chooser_notify, |st| {
                st.file_chooser_queue.pop_front()
            })
            .await)
    }

    async fn resolve_file_chooser(
        &self,
        chooser_id: &str,
        files: Vec<PathBuf>,
        payloads: Vec<FileChooserPayloadFile>,
    ) -> Result<(), EngineError> {
        let entry = self
            .shared
            .state
            .lock()
            .await
            .file_choosers
            .remove(chooser_id);
        let Some(fc) = entry else {
            return Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                format!("unknown file chooser '{chooser_id}'"),
                false,
            ));
        };

        let res = if !payloads.is_empty() {
            let payload_json = serde_json::to_value(&payloads)
                .map_err(|e| EngineError::Internal(format!("serialize file payloads: {e}")))?;
            let fn_src = r#"function(items) {
              if (!this || this.tagName !== 'INPUT' || this.type !== 'file') {
                return 'Node is not an HTMLInputElement of type file';
              }
              if (items.length > 1 && !this.multiple) {
                return 'Non-multiple file input can only accept single file';
              }
              const dt = new DataTransfer();
              for (const f of items) {
                const bin = atob(f.base64);
                const bytes = new Uint8Array(bin.length);
                for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
                dt.items.add(new File([bytes], f.name, { type: f.mime_type || 'application/octet-stream' }));
              }
              this.files = dt.files;
              this.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
              this.dispatchEvent(new Event('change', { bubbles: true }));
              return null;
            }"#;
            let call_val = self
                .conn()
                .call_target(
                    self.ppid(),
                    &fc.target_id,
                    "Runtime.callFunctionOn",
                    Some(json!({
                        "objectId": &fc.object_id,
                        "functionDeclaration": fn_src,
                        "arguments": [{ "value": payload_json }],
                        "returnByValue": true,
                    })),
                )
                .await?;
            if call_val["wasThrown"].as_bool().unwrap_or(false) {
                let msg = call_val["result"]["description"]
                    .as_str()
                    .unwrap_or("failed to set file chooser files");
                Err(EngineError::coded(
                    ErrorCode::ScriptEvaluationError,
                    msg.to_string(),
                    false,
                ))
            } else if let Some(err_msg) = call_val["result"]["value"].as_str() {
                Err(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    err_msg.to_string(),
                    false,
                ))
            } else {
                Ok(())
            }
        } else {
            match canonicalize_regular_input_files(files) {
                Err(err) => Err(err),
                Ok(paths) => {
                    let grant_res = if !paths.is_empty() {
                        self.conn()
                            .call_browser(
                                "Playwright.grantFileReadAccess",
                                Some(json!({
                                    "pageProxyId": self.ppid(),
                                    "paths": &paths,
                                })),
                            )
                            .await
                            .map(|_| ())
                    } else {
                        Ok(())
                    };
                    match grant_res {
                        Err(err) => Err(err),
                        Ok(()) => self
                            .conn()
                            .call_target(
                                self.ppid(),
                                &fc.target_id,
                                "DOM.setInputFiles",
                                Some(json!({
                                    "objectId": &fc.object_id,
                                    "paths": &paths,
                                })),
                            )
                            .await
                            .map(|_| ()),
                    }
                }
            }
        };

        self.conn().send_target_fire_and_forget(
            self.ppid(),
            &fc.target_id,
            "Runtime.releaseObject",
            Some(json!({ "objectId": &fc.object_id })),
        );
        res
    }

    async fn expose_binding(&self, name: &str) -> Result<(), EngineError> {
        let (need_install, targets) = {
            let mut st = self.shared.state.lock().await;
            if st.exposed_bindings.contains(name) {
                return Err(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    format!("Function \"{name}\" has been already registered"),
                    false,
                ));
            }
            let need = !st.binding_installed;
            st.binding_installed = true;
            st.exposed_bindings.insert(name.to_string());
            (need, st.all_live_targets())
        };

        if need_install {
            for tid in &targets {
                let _ = self
                    .conn()
                    .call_target(
                        self.ppid(),
                        tid,
                        "Runtime.addBinding",
                        Some(json!({ "name": WK_INTERNAL_BINDING_NAME })),
                    )
                    .await;
            }
        }

        self.shared.update_bootstrap_script().await;
        let wrapper_js = wk_expose_binding_wrapper_js(name);
        // Install immediately on all currently live frames' main worlds.
        let main_ctxs: Vec<(String, i64)> = {
            let st = self.shared.state.lock().await;
            let mut list = Vec::new();
            if let Some(tid) = st.active_target_id.as_ref() {
                if let Some(ctxs) = st.contexts_by_target.get(tid) {
                    for &cid in ctxs.main_by_frame.values() {
                        list.push((tid.clone(), cid));
                    }
                }
            }
            list
        };
        for (tid, cid) in main_ctxs {
            let _ = self
                .eval_in_context(&tid, cid, &wrapper_js, false, Duration::from_secs(3))
                .await;
        }
        Ok(())
    }

    async fn poll_exposed_binding(
        &self,
        timeout_ms: u64,
    ) -> Result<Option<ExposedBindingCallPayload>, EngineError> {
        Ok(self
            .poll_queue(timeout_ms, &self.shared.binding_notify, |st| {
                st.binding_queue.pop_front()
            })
            .await)
    }

    async fn resolve_exposed_binding(
        &self,
        call_id: &str,
        result: Option<Value>,
        has_result: bool,
        error: Option<&str>,
        error_stack: Option<&str>,
    ) -> Result<(), EngineError> {
        let entry = self
            .shared
            .state
            .lock()
            .await
            .pending_bindings
            .remove(call_id);
        let Some(call) = entry else {
            return Ok(());
        };
        let result_json = match result {
            Some(v) => serde_json::to_string(&v).unwrap_or_else(|_| "null".to_string()),
            None => "null".to_string(),
        };
        let error_json = match error {
            Some(e) => serde_json::to_string(e).unwrap_or_else(|_| "\"Error\"".to_string()),
            None => "null".to_string(),
        };
        let stack_json = match error_stack {
            Some(s) => serde_json::to_string(s).unwrap_or_else(|_| "null".to_string()),
            None => "null".to_string(),
        };
        let expr = format!(
            "globalThis.__playright_binding_resolve && globalThis.__playright_binding_resolve({}, {has_result}, {result_json}, {error_json}, {stack_json})",
            call.page_seq
        );
        let mut params = json!({
            "expression": expr,
            "returnByValue": true,
        });
        if call.context_id > 0 {
            params["contextId"] = json!(call.context_id);
        }
        let _ = self
            .conn()
            .call_target(self.ppid(), &call.target_id, "Runtime.evaluate", Some(params))
            .await;
        Ok(())
    }

    async fn bring_to_front(&self) -> Result<(), EngineError> {
        let (tid, _) = self.require_active_target().await?;
        self.conn()
            .call_page_proxy(
                self.ppid(),
                "Target.activate",
                Some(json!({ "targetId": tid })),
            )
            .await?;
        Ok(())
    }

    async fn list_workers(&self) -> Result<Vec<WorkerTargetInfo>, EngineError> {
        Ok(self.shared.state.lock().await.workers.list())
    }

    async fn eval_in_worker(
        &self,
        worker_id: &str,
        expression: &str,
        await_promise: bool,
    ) -> Result<Value, EngineError> {
        let worker = self
            .shared
            .state
            .lock()
            .await
            .workers
            .get(worker_id)
            .ok_or_else(|| {
                EngineError::coded(
                    ErrorCode::InvalidRequest,
                    format!("worker '{worker_id}' not found or already terminated"),
                    false,
                )
            })?;
        eval_in_wk_worker(self.conn(), self.ppid(), &worker, expression, await_promise).await
    }

    async fn list_frames(&self) -> Result<Vec<FrameInfo>, EngineError> {
        let st = self.shared.state.lock().await;
        let main_id = &st.main_frame_id;
        let mut out: Vec<FrameInfo> = st
            .frame_tree
            .values()
            .map(|f| FrameInfo {
                frame_id: f.frame_id.clone(),
                parent_frame_id: f.parent_frame_id.clone(),
                name: f.name.clone(),
                url: f.url.clone(),
                is_main: f.frame_id == *main_id || f.parent_frame_id.is_none(),
                detached: false,
            })
            .collect();
        out.sort_by_key(|f| (!f.is_main, f.frame_id.clone()));
        Ok(out)
    }

    async fn eval_in_frame(
        &self,
        frame_id: &str,
        expression: &str,
        await_promise: bool,
        timeout_ms: Option<u64>,
    ) -> Result<Value, EngineError> {
        let to_ms = timeout_ms.unwrap_or(25_000);
        self.eval_main_json_with_timeout(frame_id, expression, await_promise, to_ms)
            .await
    }

    async fn navigate_frame(
        &self,
        frame_id: &str,
        url: &str,
        wait_until: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Result<String, EngineError> {
        self.navigate_frame_with_referer(frame_id, url, None, wait_until, timeout_ms)
            .await
    }

    async fn navigate_frame_with_referer(
        &self,
        frame_id: &str,
        url: &str,
        referer: Option<&str>,
        wait_until: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Result<String, EngineError> {
        if let Some(r) = referer {
            validate_referer_header(r)
                .map_err(|msg| EngineError::coded(ErrorCode::InvalidRequest, msg, false))?;
        }
        let eff_timeout_ms = timeout_ms.unwrap_or(30_000);
        let deadline = tokio::time::Instant::now() + nav_timeout_duration(eff_timeout_ms);
        let (target_fid, is_main_frame, start_nav_seq, prev_url) = {
            let mut st = self.shared.state.lock().await;
            let fid = if frame_id.is_empty() || frame_id == "main" {
                st.main_frame_id.clone()
            } else {
                frame_id.to_string()
            };
            let is_main = fid == st.main_frame_id;
            if is_main {
                st.last_provisional_error = None;
                st.active_nav_loader_id = None;
                st.last_document_status = None;
            }
            let cur_url = st
                .frame_tree
                .get(&fid)
                .map(|f| f.url.clone())
                .unwrap_or_else(|| if is_main { st.last_url.clone() } else { String::new() });
            (fid, is_main, st.nav_counter, cur_url)
        };
        let mut params = json!({
            "url": url,
            "pageProxyId": self.ppid(),
            "frameId": &target_fid,
        });
        if let Some(r) = referer {
            if !r.is_empty() {
                params["referrer"] = json!(r);
            }
        }
        let nav_res = self
            .conn()
            .call_browser_with_timeout(
                "Playwright.navigate",
                Some(params),
                deadline.saturating_duration_since(tokio::time::Instant::now()),
            )
            .await
            .map_err(|e| {
                if e.code() == ErrorCode::SettleTimeout {
                    EngineError::coded(
                        ErrorCode::NavigationTimeout,
                        format!("navigation timed out after {eff_timeout_ms}ms: {e}"),
                        true,
                    )
                } else {
                    EngineError::coded(ErrorCode::NavigationFailed, e.to_string(), false)
                }
            })?;

        let loader_id = nav_res["loaderId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if let (true, Some(ref lid)) = (is_main_frame, &loader_id) {
            self.shared.state.lock().await.active_nav_loader_id = Some(lid.clone());
        }
        let is_same_doc_hash = loader_id.is_none()
            && url.contains('#')
            && prev_url.split('#').next().unwrap_or("") == url.split('#').next().unwrap_or("");
        let ignore_blank = !url.trim().to_ascii_lowercase().starts_with("about:");
        let wait_fid = if is_main_frame {
            "main"
        } else {
            target_fid.as_str()
        };
        if is_same_doc_hash {
            Ok(self
                .wait_for_frame_event(
                    wait_fid,
                    start_nav_seq,
                    "commit",
                    (tokio::time::Instant::now() + Duration::from_millis(250)).min(deadline),
                    false,
                )
                .await
                .map(|(u, _)| u)
                .unwrap_or_else(|_| url.to_string()))
        } else {
            self.wait_for_frame_event(
                wait_fid,
                start_nav_seq,
                wait_until.unwrap_or("load"),
                deadline,
                ignore_blank,
            )
            .await
            .map(|(u, _)| u)
        }
    }

    async fn wait_for_frame_load_state(
        &self,
        frame_id: &str,
        state: &str,
        timeout_ms: Option<u64>,
    ) -> Result<(), EngineError> {
        let deadline =
            tokio::time::Instant::now() + nav_timeout_duration(timeout_ms.unwrap_or(30_000));
        let target_state = if state.is_empty() { "load" } else { state };
        loop {
            let notified = self.shared.nav_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let st = self.shared.state.lock().await;
                if st.closed || st.crashed {
                    return Err(EngineError::Disconnected("WebKit page closed".into()));
                }
                let effective_fid = if frame_id.is_empty() || frame_id == "main" {
                    st.main_frame_id.as_str()
                } else {
                    frame_id
                };
                if let Some(frame) = st.frame_tree.get(effective_fid) {
                    let ok = match target_state {
                        "commit" => true,
                        "domcontentloaded" => frame.dom_content_loaded,
                        "networkidle" => frame.loaded && st.network.in_flight.is_empty(),
                        _ => frame.loaded,
                    };
                    if ok {
                        return Ok(());
                    }
                }
            }

            if tokio::time::Instant::now() >= deadline {
                return Err(EngineError::coded(
                    ErrorCode::NavigationTimeout,
                    format!("frame.waitForLoadState('{target_state}') timed out"),
                    true,
                ));
            }
            let step = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .min(Duration::from_millis(100));
            let _ = tokio::time::timeout(step, notified).await;
        }
    }

    async fn eval_handle(
        &self,
        expression: &str,
        args: &[HandleArg],
        return_by_value: bool,
        await_promise: bool,
        frame_id: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Result<Value, EngineError> {
        let fid = frame_id.unwrap_or("main");
        let timeout = nav_timeout_duration(timeout_ms.unwrap_or(30_000));
        let (tid, cid) = match self
            .wait_main_context(fid, timeout.min(Duration::from_secs(5)))
            .await
        {
            Ok(pair) => pair,
            Err(err) if Self::is_nav_interrupted(&err) => {
                return Err(EngineError::coded(
                    ErrorCode::ScriptEvaluationError,
                    "Execution context was destroyed",
                    true,
                ));
            }
            Err(err) => return Err(err),
        };

        let res = if args.is_empty() {
            let eval_res = match self
                .conn()
                .call_target_with_timeout(
                    self.ppid(),
                    &tid,
                    "Runtime.evaluate",
                    Some(json!({
                        "expression": expression,
                        "contextId": cid,
                        "returnByValue": return_by_value && !await_promise,
                    })),
                    timeout,
                )
                .await
            {
                Ok(v) => v,
                Err(err) => return Err(self.map_main_ctx_nav_err(&tid, cid, err).await),
            };
            if eval_res["wasThrown"].as_bool().unwrap_or(false) {
                let msg = eval_res["result"]["description"]
                    .as_str()
                    .or_else(|| eval_res["result"]["value"].as_str())
                    .unwrap_or("JS evaluation error");
                return Err(EngineError::coded(
                    ErrorCode::ScriptEvaluationError,
                    msg.to_string(),
                    false,
                ));
            }
            if await_promise {
                if let Some(oid) = eval_res["result"]["objectId"].as_str() {
                    let call_fut = self.conn().call_target_with_timeout(
                        self.ppid(),
                        &tid,
                        "Runtime.callFunctionOn",
                        Some(json!({
                            "objectId": oid,
                            "functionDeclaration": "function() { return this; }",
                            "returnByValue": return_by_value,
                            "emulateUserGesture": true,
                            "awaitPromise": true,
                        })),
                        timeout,
                    );
                    let awaited = tokio::select! {
                        biased;
                        r = call_fut => r,
                        _ = self.wait_context_invalidated(&tid, cid) => {
                            Err(EngineError::coded(
                                ErrorCode::ScriptEvaluationError,
                                "Execution context was destroyed",
                                true,
                            ))
                        }
                    };
                    let should_release = match &awaited {
                        Ok(v) => {
                            return_by_value || v["result"]["objectId"].as_str() != Some(oid)
                        }
                        Err(_) => true,
                    };
                    if should_release {
                        self.conn().send_target_fire_and_forget(
                            self.ppid(),
                            &tid,
                            "Runtime.releaseObject",
                            Some(json!({ "objectId": oid })),
                        );
                    }
                    match awaited {
                        Ok(v) => v,
                        Err(err) => return Err(self.map_main_ctx_nav_err(&tid, cid, err).await),
                    }
                } else {
                    eval_res
                }
            } else {
                eval_res
            }
        } else {
            let global_res = match self
                .conn()
                .call_target_with_timeout(
                    self.ppid(),
                    &tid,
                    "Runtime.evaluate",
                    Some(json!({
                        "expression": "globalThis",
                        "contextId": cid,
                        "returnByValue": false,
                    })),
                    Duration::from_secs(5),
                )
                .await
            {
                Ok(v) => v,
                Err(err) => return Err(self.map_main_ctx_nav_err(&tid, cid, err).await),
            };
            let global_oid = global_res["result"]["objectId"]
                .as_str()
                .ok_or_else(|| {
                    EngineError::coded(
                        ErrorCode::ScriptEvaluationError,
                        "failed to resolve globalThis handle",
                        false,
                    )
                })?
                .to_string();
            let call_args = wk_args_from_handle_args(args);
            let fn_decl = format!("function(...__pr_args) {{ return ({expression})(...__pr_args); }}");
            let call_fut = self.conn().call_target_with_timeout(
                self.ppid(),
                &tid,
                "Runtime.callFunctionOn",
                Some(json!({
                    "objectId": &global_oid,
                    "functionDeclaration": fn_decl,
                    "arguments": call_args,
                    "returnByValue": return_by_value,
                    "emulateUserGesture": true,
                    "awaitPromise": await_promise,
                })),
                timeout,
            );
            let call_res = if await_promise {
                tokio::select! {
                    biased;
                    r = call_fut => r,
                    _ = self.wait_context_invalidated(&tid, cid) => {
                        Err(EngineError::coded(
                            ErrorCode::ScriptEvaluationError,
                            "Execution context was destroyed",
                            true,
                        ))
                    }
                }
            } else {
                call_fut.await
            };
            self.conn().send_target_fire_and_forget(
                self.ppid(),
                &tid,
                "Runtime.releaseObject",
                Some(json!({ "objectId": &global_oid })),
            );
            match call_res {
                Ok(v) => v,
                Err(err) => return Err(self.map_main_ctx_nav_err(&tid, cid, err).await),
            }
        };

        if res["wasThrown"].as_bool().unwrap_or(false) {
            let msg = res["result"]["description"]
                .as_str()
                .or_else(|| res["result"]["value"].as_str())
                .unwrap_or("JS evaluation error");
            return Err(EngineError::coded(
                ErrorCode::ScriptEvaluationError,
                msg.to_string(),
                false,
            ));
        }

        if return_by_value {
            let is_undef = res["result"]["type"].as_str() == Some("undefined");
            let mut out = json!({
                "value": res["result"]["value"],
                "undefined": is_undef,
            });
            if res["result"]["type"].as_str() == Some("number") {
                if let Some(desc @ ("NaN" | "-Infinity" | "Infinity" | "-0")) =
                    res["result"]["description"].as_str()
                {
                    out["unserializable_value"] = json!(desc);
                }
            }
            return Ok(out);
        }

        let desc = self
            .remote_object_to_descriptor(&res["result"], &tid, frame_id)
            .await;
        serde_json::to_value(desc)
            .map_err(|e| EngineError::Internal(format!("encode handle descriptor: {e}")))
    }

    async fn call_on_handle(
        &self,
        handle_id: &str,
        function_declaration: &str,
        args: &[HandleArg],
        return_by_value: bool,
        await_promise: bool,
        timeout_ms: Option<u64>,
    ) -> Result<Value, EngineError> {
        let (tid, frame_id) = {
            let st = self.shared.state.lock().await;
            if let Some(meta) = st.handles.handles.get(handle_id) {
                (meta.target_id.clone(), meta.frame_id.clone())
            } else {
                let active = st.active_target_id.clone().ok_or_else(|| {
                    EngineError::Disconnected("WebKit page has no active target".into())
                })?;
                (active, None)
            }
        };
        let timeout = nav_timeout_duration(timeout_ms.unwrap_or(30_000));
        let call_args = wk_args_from_handle_args(args);
        let res = self
            .conn()
            .call_target_with_timeout(
                self.ppid(),
                &tid,
                "Runtime.callFunctionOn",
                Some(json!({
                    "objectId": handle_id,
                    "functionDeclaration": function_declaration,
                    "arguments": call_args,
                    "returnByValue": return_by_value,
                    "emulateUserGesture": true,
                    "awaitPromise": await_promise,
                })),
                timeout,
            )
            .await?;

        if res["wasThrown"].as_bool().unwrap_or(false) {
            let msg = res["result"]["description"]
                .as_str()
                .or_else(|| res["result"]["value"].as_str())
                .unwrap_or("JS evaluation error");
            return Err(EngineError::coded(
                ErrorCode::ScriptEvaluationError,
                msg.to_string(),
                false,
            ));
        }

        if return_by_value {
            let is_undef = res["result"]["type"].as_str() == Some("undefined");
            let mut out = json!({
                "value": res["result"]["value"],
                "undefined": is_undef,
            });
            if res["result"]["type"].as_str() == Some("number") {
                if let Some(desc @ ("NaN" | "-Infinity" | "Infinity" | "-0")) =
                    res["result"]["description"].as_str()
                {
                    out["unserializable_value"] = json!(desc);
                }
            }
            return Ok(out);
        }

        let desc = self
            .remote_object_to_descriptor(&res["result"], &tid, frame_id.as_deref())
            .await;
        serde_json::to_value(desc)
            .map_err(|e| EngineError::Internal(format!("encode handle descriptor: {e}")))
    }

    async fn get_handle_properties(
        &self,
        handle_id: &str,
    ) -> Result<Vec<HandlePropertyEntry>, EngineError> {
        let (tid, frame_id) = {
            let st = self.shared.state.lock().await;
            if let Some(meta) = st.handles.handles.get(handle_id) {
                (meta.target_id.clone(), meta.frame_id.clone())
            } else {
                let active = st.active_target_id.clone().ok_or_else(|| {
                    EngineError::Disconnected("WebKit page has no active target".into())
                })?;
                (active, None)
            }
        };

        let res = self
            .conn()
            .call_target(
                self.ppid(),
                &tid,
                "Runtime.getProperties",
                Some(json!({
                    "objectId": handle_id,
                    "ownProperties": true,
                })),
            )
            .await?;

        let mut out = Vec::new();
        // WebKit returns `properties` (unlike CDP's `result`) (`wkExecutionContext.js`).
        let list = res["properties"]
            .as_array()
            .or_else(|| res["result"].as_array());
        if let Some(props) = list {
            for prop in props {
                if prop["enumerable"].as_bool() != Some(true) {
                    continue;
                }
                let Some(name) = prop["name"].as_str() else {
                    continue;
                };
                let Some(val) = prop.get("value") else {
                    continue;
                };
                let descriptor = self
                    .remote_object_to_descriptor(val, &tid, frame_id.as_deref())
                    .await;
                out.push(HandlePropertyEntry {
                    name: name.to_string(),
                    descriptor,
                });
            }
        }
        Ok(out)
    }

    async fn release_handle(&self, handle_id: &str) -> Result<(), EngineError> {
        let tid_opt = {
            let mut st = self.shared.state.lock().await;
            st.handles.order.retain(|id| id != handle_id);
            st.handles
                .handles
                .remove(handle_id)
                .map(|m| m.target_id)
                .or_else(|| st.active_target_id.clone())
        };
        if let Some(tid) = tid_opt {
            self.conn().send_target_fire_and_forget(
                self.ppid(),
                &tid,
                "Runtime.releaseObject",
                Some(json!({ "objectId": handle_id })),
            );
        }
        Ok(())
    }

    async fn query_handle(
        &self,
        selector: &str,
        parent_handle_id: Option<&str>,
        frame_id: Option<&str>,
        locator: Option<&LocatorChain>,
    ) -> Result<Option<RemoteHandleDescriptor>, EngineError> {
        let val = if let Some(chain) = locator {
            let expr = build_query_chain_first_js(chain);
            self.eval_handle(&expr, &[], false, false, frame_id, Some(10_000))
                .await?
        } else if let Some(parent_id) = parent_handle_id {
            let fn_decl = build_query_selector_on_this_fn(selector, false);
            self.call_on_handle(parent_id, &fn_decl, &[], false, false, Some(10_000))
                .await?
        } else {
            let expr = build_query_selector_js(selector, false);
            self.eval_handle(&expr, &[], false, false, frame_id, Some(10_000))
                .await?
        };
        let desc: RemoteHandleDescriptor = serde_json::from_value(val)
            .map_err(|e| EngineError::Internal(format!("decode handle descriptor: {e}")))?;
        if desc.handle_id.is_none()
            || !desc.is_element
            || desc.subtype.as_deref() == Some("null")
            || desc.js_type == "undefined"
        {
            if let Some(oid) = desc.handle_id.as_deref() {
                let _ = self.release_handle(oid).await;
            }
            return Ok(None);
        }
        Ok(Some(desc))
    }

    async fn query_handles(
        &self,
        selector: &str,
        parent_handle_id: Option<&str>,
        frame_id: Option<&str>,
        locator: Option<&LocatorChain>,
    ) -> Result<Vec<RemoteHandleDescriptor>, EngineError> {
        let val = if let Some(chain) = locator {
            let expr = build_query_chain_all_js(chain);
            self.eval_handle(&expr, &[], false, false, frame_id, Some(10_000))
                .await?
        } else if let Some(parent_id) = parent_handle_id {
            let fn_decl = build_query_selector_on_this_fn(selector, true);
            self.call_on_handle(parent_id, &fn_decl, &[], false, false, Some(10_000))
                .await?
        } else {
            let expr = build_query_selector_js(selector, true);
            self.eval_handle(&expr, &[], false, false, frame_id, Some(10_000))
                .await?
        };
        let arr_desc: RemoteHandleDescriptor = serde_json::from_value(val)
            .map_err(|e| EngineError::Internal(format!("decode array handle: {e}")))?;
        let Some(arr_oid) = arr_desc.handle_id.as_deref() else {
            return Ok(Vec::new());
        };
        let props = self.get_handle_properties(arr_oid).await;
        let _ = self.release_handle(arr_oid).await;
        let props = props?;
        let mut indexed: Vec<(usize, RemoteHandleDescriptor)> = Vec::new();
        for entry in props {
            if let Ok(idx) = entry.name.parse::<usize>() {
                if entry.descriptor.handle_id.is_some() && entry.descriptor.is_element {
                    indexed.push((idx, entry.descriptor));
                } else if let Some(oid) = entry.descriptor.handle_id.as_deref() {
                    let _ = self.release_handle(oid).await;
                }
            } else if let Some(oid) = entry.descriptor.handle_id.as_deref() {
                let _ = self.release_handle(oid).await;
            }
        }
        indexed.sort_by_key(|(idx, _)| *idx);
        Ok(indexed.into_iter().map(|(_, d)| d).collect())
    }
}
