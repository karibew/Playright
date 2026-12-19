use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use globset::{Glob, GlobSet, GlobSetBuilder};
use playright_engine::{
    ActionPointResult, AssertionOutcome, BrowserEngine, CaptureOptions, CapturedFrame,
    ContextOptions, CookieRecord, ElementBoundingBox, EngineCapabilities, EngineContext,
    EngineError, EngineHealth, EnginePage, EngineRawEvent, FormFieldDraft, HitGuard, HitTarget,
    InteractiveElementRaw, LifecycleState, LocatorMode, NavigationOutcome, NavigationSignal, NavigationSignals,
    OriginStorageSnapshot, ScreencastFrame, ScrollSnapshot, SettleStateSnapshot,
};
use playright_protocol::{
    ConsoleArg, ConsoleLocation, EngineKind, ErrorCode, ExposedBindingCallPayload,
    FileChooserPayloadFile, FrameInfo, GeolocationSpec, HandleArg, HandlePropertyEntry,
    HttpCredentialsSpec, InterceptedDialogPayload, InterceptedFileChooserPayload,
    InterceptedRequestPayload, LocatorAssertionKind, LocatorChain, LocatorQueryKind, MouseButton,
    NetworkDetail, PageAssertionKind, RemoteHandleDescriptor, RouteResolution, SelectOptionSpec,
    TelemetryEventKind, ViewportConfig, WorkerTargetInfo,
};
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, oneshot, Mutex, Notify, RwLock};
use tracing::warn;

use crate::launcher::{process_tree_rss_bytes_async, ChromiumLaunchConfig};
use crate::locator_js::{
    build_assert_locator_js, build_assert_page_once_js, build_bounding_boxes_js,
    build_query_chain_all_js, build_query_chain_first_js, build_query_locator_js,
    build_query_selector_js, build_query_selector_on_this_fn, build_resolve_strict_locator_js,
    build_resolve_strict_locator_sync_js, extract_resilient_selector_fn_js,
};
use crate::scripts::{
    build_extract_interactive_js, build_resolve_selector_js, build_restore_drafts_js,
    build_storage_init_script, CAPTURE_PAGE_STATE_JS, CHECK_ACTIONABILITY_FN_JS,
    EXTRACT_OVERLAY_JS, INIT_BOOTSTRAP_JS, SELECT_OPTIONS_FN_JS,
};
use crate::transport::{CdpConnection, CdpEvent};

type TelemetryMap = Arc<RwLock<HashMap<String, Arc<Mutex<PageTelemetryState>>>>>;

type OriginSeedMap = Arc<Mutex<HashMap<String, PendingOriginSeed>>>;

const CDP_INTERNAL_BINDING_NAME: &str = "__playright_binding";
const PLAYRIGHT_REFS_OBJECT_GROUP: &str = "playright-refs";
const PLAYRIGHT_INTERACTIVE_OBJECT_GROUP: &str = "playright-interactive";

/// Polls a vector of futures concurrently without spawning tasks, so pipelined CDP calls
/// enqueue onto the pipe writer in a single burst.
async fn join_all_futs<F, T>(futs: impl IntoIterator<Item = F>) -> Vec<T>
where
    F: std::future::Future<Output = T>,
{
    struct FutSlot<F, T> {
        fut: Option<std::pin::Pin<Box<F>>>,
        out: Option<T>,
    }
    let mut slots: Vec<FutSlot<F, T>> = futs
        .into_iter()
        .map(|f| FutSlot {
            fut: Some(Box::pin(f)),
            out: None,
        })
        .collect();
    std::future::poll_fn(|cx| {
        let mut all_done = true;
        for slot in &mut slots {
            if let Some(fut) = slot.fut.as_mut() {
                if let std::task::Poll::Ready(val) = fut.as_mut().poll(cx) {
                    slot.out = Some(val);
                    slot.fut = None;
                } else {
                    all_done = false;
                }
            }
        }
        if all_done {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    slots.into_iter().filter_map(|s| s.out).collect()
}

/// Race-free `Notify`-backed queue poller: creates and `.enable()`s the `Notified` waiter
/// *before* acquiring and releasing the queue mutex on every wait iteration so a producer
/// notification between unlock and `.await` can never be lost.
async fn poll_telemetry_queue<T>(
    telemetry: &Mutex<PageTelemetryState>,
    timeout_ms: u64,
    mut pop: impl FnMut(&mut PageTelemetryState) -> Option<T>,
    get_notify: impl Fn(&PageTelemetryState) -> Arc<Notify>,
) -> Option<T> {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let notify = {
        let mut guard = telemetry.lock().await;
        if let Some(item) = pop(&mut guard) {
            return Some(item);
        }
        if timeout_ms == 0 {
            return None;
        }
        get_notify(&guard)
    };
    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let mut guard = telemetry.lock().await;
            if let Some(item) = pop(&mut guard) {
                return Some(item);
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        if tokio::time::timeout_at(deadline, notified).await.is_err() {
            return pop(&mut *telemetry.lock().await);
        }
    }
}

fn cdp_expose_binding_wrapper_js(name: &str) -> String {
    let name_json = serde_json::to_string(name).unwrap_or_else(|_| "\"\"".to_string());
    let internal_json = serde_json::to_string(CDP_INTERNAL_BINDING_NAME)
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
      return Promise.reject(new Error('PlayRight CDP binding bridge unavailable'));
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

fn extract_url_origin(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let scheme_lc = scheme.to_ascii_lowercase();
    let norm_authority = if let Some(rest_v6) = host_port.strip_prefix('[') {
        if let Some((host, tail)) = rest_v6.split_once(']') {
            let port_part = tail.strip_prefix(':').unwrap_or("");
            if (scheme_lc == "http" && port_part == "80")
                || (scheme_lc == "https" && port_part == "443")
                || port_part.is_empty()
            {
                format!("[{}]", host.to_ascii_lowercase())
            } else {
                format!("[{}]:{port_part}", host.to_ascii_lowercase())
            }
        } else {
            host_port.to_ascii_lowercase()
        }
    } else if let Some((host, port)) = host_port.rsplit_once(':') {
        if (scheme_lc == "http" && port == "80")
            || (scheme_lc == "https" && port == "443")
            || port.is_empty()
        {
            host.to_ascii_lowercase()
        } else {
            format!("{}:{port}", host.to_ascii_lowercase())
        }
    } else {
        host_port.to_ascii_lowercase()
    };
    Some(format!("{scheme_lc}://{norm_authority}"))
}

#[derive(Debug, Clone)]
struct PendingOriginSeed {
    script: String,
    registered: Vec<(String, String)>,
}

#[derive(Debug)]
struct TrackedRequest {
    method: String,
    url: String,
    resource_type: String,
    failed_status: Option<u16>,
    request_headers: BTreeMap<String, String>,
    post_data: Option<String>,
    /// CDP `request.hasPostData`: the request carries a body (possibly not inlined).
    has_post_data: bool,
    /// Frame and document (loader) that issued the request: once that document is replaced
    /// or its frame removed, Chrome may never report the end of the request.
    frame_id: String,
    loader_id: String,
    /// The URL a `route.continue({ url })` sent the request to. Chrome keeps reporting the
    /// original one in `responseReceived`; Playwright reports this one. A redirect, which
    /// replaces the entry, drops it: the next hop has its own URL.
    rewritten_url: Option<String>,
}

const MAX_HEADERS: usize = 100;
const MAX_HEADER_VALUE: usize = 4096;
const MAX_POST_DATA: usize = 64 * 1024;

/// A CDP headers object as a bounded, lower-cased map.
fn cap_headers(v: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(obj) = v.as_object() {
        for (k, val) in obj.iter().take(MAX_HEADERS) {
            let text = val.as_str().map(ToString::to_string).unwrap_or_else(|| val.to_string());
            out.insert(k.to_ascii_lowercase(), text.chars().take(MAX_HEADER_VALUE).collect());
        }
    }
    out
}

fn cap_post_data(s: &str) -> String {
    if s.len() <= MAX_POST_DATA {
        return s.to_string();
    }
    let mut end = MAX_POST_DATA;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Most `requestWillBeSentExtraInfo` header sets kept for a request not seen yet.
const EARLY_HEADERS_MAX: usize = 256;

/// Live metadata for one frame tracked by `PageTelemetryState` (main frame, same-origin
/// subframe, or out-of-process cross-origin iframe).
#[derive(Debug, Clone)]
struct TrackedFrame {
    frame_id: String,
    parent_frame_id: Option<String>,
    name: String,
    url: String,
    /// CDP flattened session owning this frame (main page session or OOPIF session).
    cdp_session_id: String,
    /// Default main-world execution context ID inside `cdp_session_id`.
    execution_context_id: Option<i64>,
    /// Latest committed CDP `loaderId` for this frame.
    loader_id: Option<String>,
    /// Whether `TelemetryEventKind::FrameAttached` has already been emitted for this frame.
    attached_emitted: bool,
    /// Monotonic insertion order for stable `page.frames()` ordering.
    order: u64,
}

#[derive(Debug)]
struct PageTelemetryState {
    in_flight: HashMap<String, TrackedRequest>,
    pending_error_bodies: HashMap<String, (String, String, u16, NetworkDetail)>,
    /// `requestWillBeSentExtraInfo` headers that arrived before their `requestWillBeSent`.
    early_request_headers: HashMap<String, BTreeMap<String, String>>,
    /// Arrival order of `early_request_headers` keys (may hold keys already removed).
    early_order: VecDeque<String>,
    events_tx: broadcast::Sender<EngineRawEvent>,
    intercept_queue: VecDeque<InterceptedRequestPayload>,
    intercept_notify: Arc<Notify>,
    /// Originating flattened CDP `sessionId` for each paused `Fetch.requestPaused` `intercept_id`,
    /// so OOPIF intercepts resolve on the OOPIF session rather than the main frame session.
    intercept_sessions: HashMap<String, String>,
    /// `Network` request id of each paused request (by its `Fetch` request id) not yet
    /// resolved, to tie a `route.continue({ url })` to the request reported later.
    intercept_network_ids: HashMap<String, String>,
    /// `route.continue({ url })` rewrites of requests Chrome has not reported yet, by
    /// `Network` request id.
    early_rewrites: HashMap<String, String>,
    intercept_dialogs: bool,
    next_dialog_id: u64,
    /// Pending intercepted JS dialogs `(dialog_id, originating_cdp_session_id)` in FIFO order across frames.
    pending_dialogs: VecDeque<(String, String)>,
    dialog_queue: VecDeque<InterceptedDialogPayload>,
    dialog_notify: Arc<Notify>,
    intercept_file_chooser: bool,
    next_file_chooser_id: u64,
    file_choosers: HashMap<String, (String, Option<i64>)>,
    file_chooser_order: VecDeque<String>,
    file_chooser_queue: VecDeque<InterceptedFileChooserPayload>,
    file_chooser_notify: Arc<Notify>,
    file_chooser_op_lock: Arc<Mutex<()>>,
    exposed_bindings: HashSet<String>,
    cdp_binding_installed: bool,
    next_binding_call_id: u64,
    pending_bindings: HashMap<String, (String, i64, u64)>,
    pending_binding_order: VecDeque<String>,
    binding_queue: VecDeque<ExposedBindingCallPayload>,
    binding_notify: Arc<Notify>,
    /// Active dedicated WebWorkers attached to this page via `Target.setAutoAttach`.
    workers: Vec<WorkerTargetInfo>,
    /// Cached CDP flattened session IDs for attached service workers (`targetId -> sessionId`).
    service_worker_sessions: HashMap<String, String>,
    origin_seeds: Option<OriginSeedMap>,
    /// Emulated media state (media type, color scheme, reduced motion, forced colors, contrast)
    /// currently in force.
    media_emulation: MediaEmulation,
    /// Ids of the frames of this page (the target id is the main frame's), to route a download
    /// reported by the browser to the page that started it.
    frames: HashSet<String>,
    /// The browser context this page lives in, for the download directory.
    browser_context_id: String,
    /// HTTP Basic/Digest credentials configured on the context, if any.
    http_credentials: Option<HttpCredentialsSpec>,
    /// `Fetch.authRequired` request IDs we already supplied credentials for (prevents infinite 401 loops).
    attempted_auth_requests: HashSet<String>,
    /// Arrival order for `attempted_auth_requests`, to bound memory if `Fetch.RequestId` differs from `Network.RequestId`.
    attempted_auth_order: VecDeque<String>,
    /// Whether `page.route()` / `context.route()` has active user patterns on this page.
    has_user_routes: bool,
    /// Paused intercept headers that received origin-scoped `send: 'always'` Basic `Authorization`,
    /// preserved across `RouteResolution::Continue` when the caller omits `headers`.
    pending_auth_intercept_headers: HashMap<String, BTreeMap<String, String>>,
    /// Emulation settings propagated to newly attached dedicated Web Workers.
    worker_ua_override: Option<Value>,
    worker_locale: Option<String>,
    worker_timezone: Option<String>,
    /// Main frame target ID and main CDP session ID of this page.
    main_frame_id: String,
    main_cdp_session_id: String,
    /// Live frame tree indexed by CDP `frameId` (includes OOPIFs).
    frame_tree: HashMap<String, TrackedFrame>,
    frame_order_seq: u64,
    /// Attached OOPIF flattened sessions (`cdp_session_id -> root frame_id`).
    oopif_sessions: HashMap<String, String>,
    /// Whether JavaScript execution is enabled for this page (propagated to OOPIFs).
    javascript_enabled: bool,
    /// Current `Fetch.enable` parameters when user routes or HTTP auth interception are active,
    /// propagated automatically to newly attached OOPIFs.
    active_fetch_params: Option<Value>,
    /// Shared context-level init scripts, extra headers, offline state, and geolocation, plus
    /// page-level init scripts & emulation flags so OOPIFs inherit complete configuration.
    context_init_scripts: Option<Arc<Mutex<Vec<String>>>>,
    page_init_scripts: Vec<String>,
    context_extra_headers: Option<Arc<Mutex<BTreeMap<String, String>>>>,
    context_offline: Option<Arc<AtomicBool>>,
    context_geolocation: Option<Arc<Mutex<Option<GeolocationSpec>>>>,
    has_touch: bool,
    ignore_https_errors: bool,
    user_agent: Option<String>,
}

/// Where a browser context's downloads are stored: private to the daemon, removed when the
/// context is disposed (never the user's Downloads folder).
fn download_dir(browser_context_id: &str) -> PathBuf {
    download_root().join(browser_context_id)
}

fn download_root() -> PathBuf {
    if let Some(root) = playright_engine::DOWNLOAD_ROOT.get() {
        return root.join("chromium");
    }
    std::env::temp_dir()
        .join("playright-downloads")
        .join(std::process::id().to_string())
}

impl PageTelemetryState {
    /// Forgets the requests of documents that are gone: those of `frame_id` issued by another
    /// document than `current_loader` (the frame navigated), or every request of `frame_id`
    /// when `current_loader` is `None` (the frame was removed). Chrome does not always send
    /// `loadingFinished` / `loadingFailed` for them (a `fetch` whose page navigated away before
    /// its body was read), and a request left in flight would hold every settle until its
    /// timeout. A 4xx/5xx response still waiting for its body is reported without it.
    ///
    /// When the main frame commits a new document (`main_frame`), the iframes of the old one go
    /// with it: their requests are forgotten too. Requests tied to no frame (workers) are kept.
    fn forget_requests_of_gone_documents(
        &mut self,
        frame_id: &str,
        current_loader: Option<&str>,
        main_frame: bool,
    ) {
        let gone: Vec<String> = self
            .in_flight
            .iter()
            .filter(|(_, r)| {
                if r.frame_id != frame_id {
                    return main_frame && current_loader.is_some() && !r.frame_id.is_empty();
                }
                match current_loader {
                    Some(loader) => !r.loader_id.is_empty() && r.loader_id != loader,
                    None => true,
                }
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in gone {
            self.in_flight.remove(&id);
            self.early_request_headers.remove(&id);
            self.attempted_auth_requests.remove(&id);
            if let Some((method, url, status, detail)) = self.pending_error_bodies.remove(&id) {
                let _ = self.events_tx.send(EngineRawEvent::Telemetry(TelemetryEventKind::HttpFailure {
                    method,
                    url,
                    status,
                    body_preview: None,
                    request_id: Some(id),
                    detail,
                }));
            }
        }
    }

    /// Settles the paused request `intercept_id`: when it continues to another `url`, the
    /// request is reported under that URL from now on, as in Playwright.
    /// Chrome may report the request (`requestWillBeSent`) only after the handler is done: the
    /// rewrite then waits for it. Bounded like `early_request_headers`.
    /// When `requestWillBeSent` already ran with the pre-rewrite URL and the route changed it,
    /// emit `RequestStarted` under the rewritten URL so `waitForRequest(rewrittenUrl)` resolves.
    fn settle_intercept(&mut self, intercept_id: &str, url: Option<&str>) {
        let network_id = self.intercept_network_ids.remove(intercept_id);
        let (Some(network_id), Some(url)) = (network_id, url) else { return };
        if let Some(req) = self.in_flight.get_mut(&network_id) {
            let changed = req.rewritten_url.as_deref().unwrap_or(&req.url) != url;
            req.rewritten_url = Some(url.to_string());
            if changed {
                let _ = self.events_tx.send(EngineRawEvent::Telemetry(
                    TelemetryEventKind::RequestStarted {
                        method: req.method.clone(),
                        url: url.to_string(),
                        request_id: Some(network_id),
                        resource_type: Some(req.resource_type.to_ascii_lowercase()),
                        detail: NetworkDetail {
                            request_headers: req.request_headers.clone(),
                            post_data: req.post_data.clone(),
                            ..NetworkDetail::default()
                        },
                    },
                ));
            }
        } else if self.early_rewrites.len() < EARLY_HEADERS_MAX {
            self.early_rewrites.insert(network_id, url.to_string());
        }
    }

    /// The rewrite settled for `req_id` before Chrome reported it, now that it does. A redirect
    /// hop has its own URL: the rewrite (of the previous hop) is dropped.
    fn take_early_rewrite(&mut self, req_id: &str, redirect: bool) -> Option<String> {
        self.early_rewrites.remove(req_id).filter(|_| !redirect)
    }

    /// Keeps the headers of a request not seen yet. Bounded: when full, the oldest arrival goes
    /// (its request never showed up).
    fn stash_early_headers(&mut self, req_id: String, headers: BTreeMap<String, String>) {
        if !self.early_request_headers.contains_key(&req_id) {
            while self.early_request_headers.len() >= EARLY_HEADERS_MAX {
                match self.early_order.pop_front() {
                    Some(old) => {
                        self.early_request_headers.remove(&old);
                    }
                    None => break,
                }
            }
            self.early_order.push_back(req_id.clone());
            if self.early_order.len() > EARLY_HEADERS_MAX * 4 {
                let live: HashSet<String> = self.early_request_headers.keys().cloned().collect();
                self.early_order.retain(|k| live.contains(k));
            }
        }
        self.early_request_headers.entry(req_id).or_default().extend(headers);
    }

    fn new() -> Self {
        let (events_tx, _) = broadcast::channel(512);
        Self {
            in_flight: HashMap::new(),
            pending_error_bodies: HashMap::new(),
            early_request_headers: HashMap::new(),
            early_order: VecDeque::new(),
            events_tx,
            intercept_queue: VecDeque::new(),
            intercept_notify: Arc::new(Notify::new()),
            intercept_sessions: HashMap::new(),
            intercept_network_ids: HashMap::new(),
            early_rewrites: HashMap::new(),
            intercept_dialogs: false,
            next_dialog_id: 1,
            pending_dialogs: VecDeque::new(),
            dialog_queue: VecDeque::new(),
            dialog_notify: Arc::new(Notify::new()),
            intercept_file_chooser: false,
            next_file_chooser_id: 1,
            file_choosers: HashMap::new(),
            file_chooser_order: VecDeque::new(),
            file_chooser_queue: VecDeque::new(),
            file_chooser_notify: Arc::new(Notify::new()),
            file_chooser_op_lock: Arc::new(Mutex::new(())),
            exposed_bindings: HashSet::new(),
            cdp_binding_installed: false,
            next_binding_call_id: 1,
            pending_bindings: HashMap::new(),
            pending_binding_order: VecDeque::new(),
            binding_queue: VecDeque::new(),
            binding_notify: Arc::new(Notify::new()),
            workers: Vec::new(),
            service_worker_sessions: HashMap::new(),
            origin_seeds: None,
            media_emulation: MediaEmulation::default(),
            frames: HashSet::new(),
            browser_context_id: String::new(),
            http_credentials: None,
            attempted_auth_requests: HashSet::new(),
            attempted_auth_order: VecDeque::new(),
            has_user_routes: false,
            pending_auth_intercept_headers: HashMap::new(),
            worker_ua_override: None,
            worker_locale: None,
            worker_timezone: None,
            main_frame_id: String::new(),
            main_cdp_session_id: String::new(),
            frame_tree: HashMap::new(),
            frame_order_seq: 1,
            oopif_sessions: HashMap::new(),
            javascript_enabled: true,
            active_fetch_params: None,
            context_init_scripts: None,
            page_init_scripts: Vec::new(),
            context_extra_headers: None,
            context_offline: None,
            context_geolocation: None,
            has_touch: false,
            ignore_https_errors: false,
            user_agent: None,
        }
    }

    fn init_main_frame(&mut self, frame_id: String, cdp_session_id: String) {
        self.frames.insert(frame_id.clone());
        self.main_frame_id = frame_id.clone();
        self.main_cdp_session_id = cdp_session_id.clone();
        self.frame_tree.insert(
            frame_id.clone(),
            TrackedFrame {
                frame_id,
                parent_frame_id: None,
                name: String::new(),
                url: "about:blank".to_string(),
                cdp_session_id,
                execution_context_id: None,
                loader_id: None,
                attached_emitted: true,
                order: 0,
            },
        );
    }

    fn next_frame_order(&mut self) -> u64 {
        let ord = self.frame_order_seq;
        self.frame_order_seq = self.frame_order_seq.saturating_add(1);
        ord
    }

    /// Removes `frame_id` and any descendants from `frame_tree`, returning all removed IDs.
    fn remove_frame_subtree(&mut self, root_id: &str) -> Vec<String> {
        let mut to_remove = vec![root_id.to_string()];
        let mut idx = 0;
        while idx < to_remove.len() {
            let parent = to_remove[idx].clone();
            idx += 1;
            let children: Vec<String> = self
                .frame_tree
                .values()
                .filter(|f| f.parent_frame_id.as_deref() == Some(parent.as_str()))
                .map(|f| f.frame_id.clone())
                .collect();
            for c in children {
                if !to_remove.contains(&c) {
                    to_remove.push(c);
                }
            }
        }
        let mut removed = Vec::new();
        for id in to_remove {
            if id == self.main_frame_id {
                continue;
            }
            if self.frame_tree.remove(&id).is_some() {
                removed.push(id.clone());
            }
            if self.frames.len() > 1 {
                self.frames.remove(&id);
            }
        }
        removed
    }

    /// Snapshot of all live frames in DFS pre-order (main frame first).
    fn snapshot_frames(&self) -> Vec<FrameInfo> {
        let mut out = Vec::with_capacity(self.frame_tree.len());
        let mut visited = HashSet::with_capacity(self.frame_tree.len());

        fn dfs(
            id: &str,
            main_id: &str,
            tree: &HashMap<String, TrackedFrame>,
            visited: &mut HashSet<String>,
            out: &mut Vec<FrameInfo>,
        ) {
            if !visited.insert(id.to_string()) {
                return;
            }
            if let Some(f) = tree.get(id) {
                out.push(FrameInfo {
                    frame_id: f.frame_id.clone(),
                    parent_frame_id: f.parent_frame_id.clone(),
                    name: f.name.clone(),
                    url: f.url.clone(),
                    is_main: f.frame_id == main_id,
                    detached: false,
                });
                let mut children: Vec<&TrackedFrame> = tree
                    .values()
                    .filter(|c| c.parent_frame_id.as_deref() == Some(id))
                    .collect();
                children.sort_by_key(|c| c.order);
                for c in children {
                    dfs(&c.frame_id, main_id, tree, visited, out);
                }
            }
        }

        if !self.main_frame_id.is_empty() && self.frame_tree.contains_key(&self.main_frame_id) {
            dfs(
                &self.main_frame_id,
                &self.main_frame_id,
                &self.frame_tree,
                &mut visited,
                &mut out,
            );
        }
        let mut remaining: Vec<&TrackedFrame> = self
            .frame_tree
            .values()
            .filter(|f| !visited.contains(&f.frame_id))
            .collect();
        remaining.sort_by_key(|f| f.order);
        for f in remaining {
            dfs(
                &f.frame_id,
                &self.main_frame_id,
                &self.frame_tree,
                &mut visited,
                &mut out,
            );
        }
        out
    }
}

fn origins_match(expected: &str, actual: &str) -> bool {
    match (extract_url_origin(expected), extract_url_origin(actual)) {
        (Some(a), Some(b)) => a == b,
        _ => expected.trim().trim_end_matches('/').eq_ignore_ascii_case(actual.trim().trim_end_matches('/')),
    }
}

fn basic_auth_header(username: &str, password: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
    format!("Basic {encoded}")
}

fn merge_always_auth_headers(
    headers: &BTreeMap<String, String>,
    http_credentials: Option<&HttpCredentialsSpec>,
) -> BTreeMap<String, String> {
    let mut out = headers.clone();
    if let Some(creds) = http_credentials {
        if creds.send.as_deref() == Some("always")
            && creds.origin.is_none()
            && !out.keys().any(|k| k.eq_ignore_ascii_case("authorization"))
        {
            out.insert(
                "Authorization".to_string(),
                basic_auth_header(&creds.username, &creds.password),
            );
        }
    }
    out
}

fn auth_origin_url_pattern(creds: &HttpCredentialsSpec) -> Option<String> {
    if creds.send.as_deref() != Some("always") {
        return None;
    }
    let origin = creds.origin.as_deref()?;
    let normalized = extract_url_origin(origin)
        .unwrap_or_else(|| origin.trim().trim_end_matches('/').to_string());
    if normalized.is_empty() {
        return None;
    }
    Some(format!("{normalized}*"))
}

fn fetch_enable_params_for_auth(creds: &HttpCredentialsSpec) -> Value {
    if let Some(pattern) = auth_origin_url_pattern(creds) {
        return json!({
            "handleAuthRequests": true,
            "patterns": [{ "urlPattern": pattern, "requestStage": "Request" }],
        });
    }
    json!({
        "handleAuthRequests": true,
        "patterns": [{ "urlPattern": "*", "requestStage": "Request" }],
    })
}

struct PrewarmedSlot {
    browser_context_id: String,
    target_id: String,
    cdp_session_id: String,
    telemetry: Arc<Mutex<PageTelemetryState>>,
    events_tx: broadcast::Sender<EngineRawEvent>,
}

const DEFAULT_TRACING_CATEGORIES: &[&str] = &[
    "-*",
    "devtools.timeline",
    "v8.execute",
    "disabled-by-default-devtools.timeline",
    "disabled-by-default-devtools.timeline.frame",
    "toplevel",
    "blink.console",
    "blink.user_timing",
    "latencyInfo",
    "disabled-by-default-devtools.timeline.stack",
    "disabled-by-default-v8.cpu_profiler",
];

struct ActiveBrowserTrace {
    collector: tokio::task::JoinHandle<Result<Vec<Value>, EngineError>>,
    cancel_tx: oneshot::Sender<()>,
}

pub struct ChromiumEngine {
    launch_cfg: ChromiumLaunchConfig,
    conn: Arc<CdpConnection>,
    prewarmed: Arc<Mutex<VecDeque<PrewarmedSlot>>>,
    prewarmed_target: usize,
    inflight_replenishing: Arc<AtomicUsize>,
    page_dispatchers: TelemetryMap,
    download_retry_notify: Arc<Notify>,
    shutting_down: Arc<AtomicBool>,
    /// Browser-level raw CDP sessions (`browser.newBrowserCDPSession()`), by local id.
    browser_raw_sessions: Mutex<HashMap<String, Arc<RawCdpSession>>>,
    next_browser_cdp_id: AtomicU64,
    /// Active browser-level CDP trace (`browser.startTracing()` / `browser.stopTracing()`).
    active_trace: Mutex<Option<ActiveBrowserTrace>>,
}

impl ChromiumEngine {
    pub fn browser_pid(&self) -> Option<u32> {
        self.conn.is_alive().then(|| self.conn.pid())
    }

    /// Headless shell can use the same executable name for every process role.
    pub async fn renderer_pids(&self) -> Result<Vec<u32>, EngineError> {
        let result = self.conn.call_with_timeout(
            None, "SystemInfo.getProcessInfo", None, Duration::from_millis(500),
        ).await?;
        Ok(result["processInfo"].as_array().into_iter().flatten()
            .filter(|p| p["type"] == "renderer")
            .filter_map(|p| u32::try_from(p["id"].as_u64()?).ok()).collect())
    }

    pub async fn launch(
        launch_cfg: ChromiumLaunchConfig,
        prewarmed_target: usize,
    ) -> Result<Arc<Self>, EngineError> {
        let backoffs_ms = [50u64, 100, 200, 400];
        let mut last_err = None;
        for attempt in 0..=backoffs_ms.len() {
            if attempt > 0 {
                for lock_name in ["SingletonLock", "SingletonSocket", "SingletonCookie"] {
                    let _ = std::fs::remove_file(launch_cfg.user_data_dir.join(lock_name));
                }
                tokio::time::sleep(Duration::from_millis(backoffs_ms[attempt - 1])).await;
            }
            match Self::launch_once(launch_cfg.clone(), prewarmed_target).await {
                Ok(eng) => return Ok(eng),
                Err(err)
                    if matches!(err, EngineError::Disconnected(_))
                        || is_cdp_call_timeout(&err) =>
                {
                    last_err = Some(err);
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            EngineError::Disconnected("Chromium disconnected during launch".to_string())
        }))
    }

    async fn launch_once(
        launch_cfg: ChromiumLaunchConfig,
        prewarmed_target: usize,
    ) -> Result<Arc<Self>, EngineError> {
        let conn = CdpConnection::spawn(&launch_cfg)?;
        let handshake_timeout = launch_cfg
            .launch_timeout_ms
            .map(|ms| Duration::from_millis(ms.max(1000)))
            .unwrap_or(Duration::from_secs(10));
        if let Err(err) = conn
            .call_with_timeout(None, "Browser.getVersion", None, handshake_timeout)
            .await
        {
            conn.shutdown().await;
            return Err(err);
        }
        let page_dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
        let download_retry_notify = Arc::new(Notify::new());
        let shutting_down = Arc::new(AtomicBool::new(false));
        let browser_rx = conn.subscribe_browser_events();

        let engine = Arc::new(Self {
            launch_cfg,
            conn: conn.clone(),
            prewarmed: Arc::new(Mutex::new(VecDeque::new())),
            prewarmed_target: prewarmed_target.max(1),
            inflight_replenishing: Arc::new(AtomicUsize::new(0)),
            page_dispatchers: page_dispatchers.clone(),
            download_retry_notify: Arc::clone(&download_retry_notify),
            shutting_down: shutting_down.clone(),
            browser_raw_sessions: Mutex::new(HashMap::new()),
            next_browser_cdp_id: AtomicU64::new(1),
            active_trace: Mutex::new(None),
        });

        tokio::spawn(cdp_browser_event_router(
            browser_rx,
            page_dispatchers,
            download_retry_notify,
            shutting_down,
        ));
        match tokio::time::timeout(
            Duration::from_secs(15),
            engine.replenish_prewarmed_sync(),
        )
        .await
        {
            Ok(Ok(())) => Ok(engine),
            Ok(Err(err)) => {
                let _ = engine.shutdown().await;
                Err(err)
            }
            Err(_) => {
                let _ = engine.shutdown().await;
                Err(EngineError::Internal(
                    "CDP call timed out: prewarmed context initialization".to_string(),
                ))
            }
        }
    }

    pub fn launch_config(&self) -> &ChromiumLaunchConfig {
        &self.launch_cfg
    }

    async fn create_raw_slot(&self) -> Result<PrewarmedSlot, EngineError> {
        create_slot_standalone(
            &self.conn,
            &self.page_dispatchers,
            &self.download_retry_notify,
            &self.shutting_down,
        )
        .await
    }

    async fn replenish_prewarmed_sync(&self) -> Result<(), EngineError> {
        let current = self.prewarmed.lock().await.len();
        for _ in current..self.prewarmed_target {
            if !self.conn.is_alive() || self.shutting_down.load(Ordering::Relaxed) {
                break;
            }
            let slot = self.create_raw_slot().await?;
            self.prewarmed.lock().await.push_back(slot);
        }
        Ok(())
    }
}

#[async_trait]
impl BrowserEngine for ChromiumEngine {
    fn kind(&self) -> EngineKind {
        EngineKind::Chromium
    }

    fn capabilities(&self) -> EngineCapabilities {
        EngineCapabilities {
            supports_backend_node_id: true,
            supports_freeze_lifecycle: true,
            supports_network_body: true,
            supports_network_interception: true,
        }
    }

    async fn health_check(&self) -> Result<EngineHealth, EngineError> {
        let alive = self.conn.is_alive();
        let pid = Some(self.conn.pid());
        let tree_rss_bytes = if alive {
            process_tree_rss_bytes_async(self.conn.pid()).await
        } else {
            0
        };
        let prewarmed_count = self.prewarmed.lock().await.len();
        Ok(EngineHealth {
            alive,
            pid,
            tree_rss_bytes,
            prewarmed_count,
        })
    }

    async fn claim_context(
        &self,
        opts: ContextOptions,
    ) -> Result<Box<dyn EngineContext>, EngineError> {
        let slot = {
            let mut guard = self.prewarmed.lock().await;
            guard.pop_front()
        };
        let slot = match slot {
            Some(s) => s,
            None => self.create_raw_slot().await?,
        };

        // Trigger bounded async replenishment without over-provisioning on burst claims.
        {
            let target = self.prewarmed_target;
            let current_len = self.prewarmed.lock().await.len();
            let mut inflight_cur = self.inflight_replenishing.load(Ordering::Acquire);
            while current_len + inflight_cur < target {
                match self.inflight_replenishing.compare_exchange(
                    inflight_cur,
                    inflight_cur + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        let conn = self.conn.clone();
                        let prewarmed = self.prewarmed.clone();
                        let inflight = self.inflight_replenishing.clone();
                        let dispatchers = self.page_dispatchers.clone();
                        let download_retry_notify = Arc::clone(&self.download_retry_notify);
                        let shutting_down = self.shutting_down.clone();
                        tokio::spawn(async move {
                            if prewarmed.lock().await.len() < target
                                && conn.is_alive()
                                && !shutting_down.load(Ordering::Relaxed)
                            {
                                if let Ok(new_slot) = create_slot_standalone(
                                    &conn,
                                    &dispatchers,
                                    &download_retry_notify,
                                    &shutting_down,
                                )
                                .await
                                {
                                    prewarmed.lock().await.push_back(new_slot);
                                }
                            }
                            inflight.fetch_sub(1, Ordering::AcqRel);
                        });
                        break;
                    }
                    Err(actual) => inflight_cur = actual,
                }
            }
        }

        let mut known = HashSet::new();
        known.insert(slot.target_id.clone());
        let mut sessions = HashSet::new();
        sessions.insert(slot.cdp_session_id.clone());
        let origin_seeds: OriginSeedMap = Arc::new(Mutex::new(HashMap::new()));
        let init_scripts = Arc::new(Mutex::new(Vec::new()));
        let extra_headers = Arc::new(Mutex::new(opts.extra_headers.clone()));
        let offline = Arc::new(AtomicBool::new(false));
        let geolocation = Arc::new(Mutex::new(None));
        {
            let mut tel = slot.telemetry.lock().await;
            tel.origin_seeds = Some(Arc::clone(&origin_seeds));
            tel.http_credentials = opts.http_credentials.clone();
            tel.active_fetch_params = opts
                .http_credentials
                .as_ref()
                .map(fetch_enable_params_for_auth);
            tel.context_init_scripts = Some(Arc::clone(&init_scripts));
            tel.context_extra_headers = Some(Arc::clone(&extra_headers));
            tel.context_offline = Some(Arc::clone(&offline));
            tel.context_geolocation = Some(Arc::clone(&geolocation));
            tel.has_touch = opts.has_touch;
            tel.ignore_https_errors = opts.ignore_https_errors;
            tel.user_agent = opts.user_agent.clone();
            tel.javascript_enabled = opts.javascript_enabled;
        }
        let ctx = ChromiumContext {
            conn: self.conn.clone(),
            browser_context_id: slot.browser_context_id,
            target_id: slot.target_id,
            cdp_session_id: slot.cdp_session_id,
            telemetry: slot.telemetry,
            events_tx: slot.events_tx,
            page_dispatchers: self.page_dispatchers.clone(),
            download_retry_notify: Arc::clone(&self.download_retry_notify),
            shutting_down: Arc::clone(&self.shutting_down),
            viewport: Arc::new(Mutex::new(opts.viewport.clone())),
            owns_browser_context: true,
            init_scripts,
            extra_headers,
            known_targets: Arc::new(Mutex::new(known)),
            context_sessions: Arc::new(Mutex::new(sessions)),
            origin_seeds,
            target_create_lock: Arc::new(Mutex::new(())),
            headless: self.launch_cfg.headless,
            binary_path: Arc::from(self.launch_cfg.binary_path.as_path()),
            permissions: Arc::new(Mutex::new(BTreeMap::new())),
            ignore_https_errors: opts.ignore_https_errors,
            offline,
            geolocation,
            is_mobile: opts.is_mobile,
            has_touch: opts.has_touch,
            user_agent: opts.user_agent.clone(),
            http_credentials: opts.http_credentials.clone(),
            javascript_enabled: opts.javascript_enabled,
        };

        ctx.apply_viewport(&opts.viewport).await?;
        // Advertise touch support without converting mouse input to touch.
        // tap() dispatches touch events explicitly and click() needs mouse events.
        if ctx.has_touch {
            ctx.conn
                .call(
                    Some(&ctx.cdp_session_id),
                    "Emulation.setTouchEmulationEnabled",
                    Some(json!({ "enabled": true, "maxTouchPoints": 1 })),
                )
                .await?;
        }
        if let Some(ref ua) = ctx.user_agent {
            ctx.conn
                .call(
                    Some(&ctx.cdp_session_id),
                    "Emulation.setUserAgentOverride",
                    Some(json!({ "userAgent": ua })),
                )
                .await?;
        }
        let effective_headers =
            merge_always_auth_headers(&opts.extra_headers, opts.http_credentials.as_ref());
        if !effective_headers.is_empty() {
            ctx.set_extra_headers(opts.extra_headers).await?;
        }
        if let Some(ref creds) = ctx.http_credentials {
            ctx.conn
                .call(
                    Some(&ctx.cdp_session_id),
                    "Fetch.enable",
                    Some(fetch_enable_params_for_auth(creds)),
                )
                .await?;
        }
        if opts.ignore_https_errors {
            ctx.conn
                .call(
                    Some(&ctx.cdp_session_id),
                    "Security.setIgnoreCertificateErrors",
                    Some(json!({ "ignore": true })),
                )
                .await?;
        }
        if !opts.javascript_enabled {
            ctx.telemetry.lock().await.javascript_enabled = false;
            ctx.conn
                .call(
                    Some(&ctx.cdp_session_id),
                    "Emulation.setScriptExecutionDisabled",
                    Some(json!({ "value": true })),
                )
                .await?;
        }

        Ok(Box::new(ctx))
    }

    async fn shutdown(&self) -> Result<(), EngineError> {
        self.shutting_down.store(true, Ordering::Relaxed);
        if let Some(trace) = self.active_trace.lock().await.take() {
            let _ = trace.cancel_tx.send(());
            trace.collector.abort();
        }
        self.browser_raw_sessions.lock().await.clear();
        let _ = self
            .conn
            .call_with_timeout(None, "Browser.close", None, Duration::from_secs(2))
            .await;
        self.conn.shutdown().await;
        let _ = std::fs::remove_dir_all(download_root());
        Ok(())
    }

    async fn browser_cdp_session_attach(&self) -> Result<String, EngineError> {
        const MAX_BROWSER_RAW_SESSIONS: usize = 64;
        let mut sessions = self.browser_raw_sessions.lock().await;
        if sessions.len() >= MAX_BROWSER_RAW_SESSIONS {
            return Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                format!("maximum concurrent browser CDP sessions ({MAX_BROWSER_RAW_SESSIONS}) exceeded"),
                false,
            ));
        }
        let rx = self.conn.subscribe_browser_events();
        let id = format!(
            "browser-cdp-{}",
            self.next_browser_cdp_id.fetch_add(1, Ordering::Relaxed)
        );
        sessions.insert(id.clone(), Arc::new(RawCdpSession::new(rx)));
        Ok(id)
    }

    async fn browser_cdp_session_send(
        &self,
        cdp_session_id: &str,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, EngineError> {
        let session = self
            .browser_raw_sessions
            .lock()
            .await
            .get(cdp_session_id)
            .cloned()
            .ok_or_else(|| raw_cdp_session_detached(Some(method)))?;
        if session.check_detached_browser().await {
            return Err(raw_cdp_session_detached(Some(method)));
        }
        self.conn
            .call(None, method, params)
            .await
            .map_err(|err| match err {
                EngineError::Coded {
                    code,
                    message,
                    retryable,
                } => EngineError::Coded {
                    code,
                    message: format!("Protocol error ({method}): {message}"),
                    retryable,
                },
                EngineError::Internal(message) => {
                    EngineError::Internal(format!("Protocol error ({method}): {message}"))
                }
                other => other,
            })
    }

    async fn browser_cdp_session_poll(
        &self,
        cdp_session_id: &str,
        after_seq: u64,
        timeout_ms: u64,
    ) -> Result<(Vec<Value>, bool), EngineError> {
        let session = self
            .browser_raw_sessions
            .lock()
            .await
            .get(cdp_session_id)
            .cloned()
            .ok_or_else(|| raw_cdp_session_detached(None))?;
        Ok(session.poll(None, after_seq, timeout_ms).await)
    }

    async fn browser_cdp_session_detach(&self, cdp_session_id: &str) -> Result<(), EngineError> {
        self.browser_raw_sessions.lock().await.remove(cdp_session_id);
        Ok(())
    }

    async fn browser_start_tracing(
        &self,
        screenshots: bool,
        categories: Option<Vec<String>>,
    ) -> Result<(), EngineError> {
        let mut guard = self.active_trace.lock().await;
        if guard.is_some() {
            return Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                "Cannot start recording trace twice".to_string(),
                false,
            ));
        }
        let mut cats: Vec<String> = categories.unwrap_or_else(|| {
            DEFAULT_TRACING_CATEGORIES
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        });
        if screenshots
            && !cats
                .iter()
                .any(|c| c == "disabled-by-default-devtools.screenshot")
        {
            cats.push("disabled-by-default-devtools.screenshot".to_string());
        }

        let mut rx = self.conn.subscribe_browser_events();
        let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
        let collector = tokio::spawn(async move {
            const MAX_BROWSER_TRACE_BYTES: usize = 32 * 1024 * 1024;
            let mut events: Vec<Value> = Vec::new();
            let mut approx_bytes: usize = 0;
            let mut truncated = false;
            loop {
                tokio::select! {
                    _ = &mut cancel_rx => {
                        return Err(EngineError::Internal("browser tracing cancelled".to_string()));
                    }
                    recv = rx.recv() => {
                        match recv {
                            Some(ev) if ev.session_id.is_none() => {
                                if ev.method == "Tracing.dataCollected" {
                                    if !truncated {
                                        if let Some(arr) = ev.params["value"].as_array() {
                                            for item in arr {
                                                let sz = serde_json::to_string(item).map(|s| s.len()).unwrap_or(64);
                                                if approx_bytes.saturating_add(sz) > MAX_BROWSER_TRACE_BYTES {
                                                    warn!(
                                                        "browser tracing exceeded {MAX_BROWSER_TRACE_BYTES} byte cap; dropping further trace chunks"
                                                    );
                                                    truncated = true;
                                                    break;
                                                }
                                                approx_bytes += sz;
                                                events.push(item.clone());
                                            }
                                        }
                                    }
                                } else if ev.method == "Tracing.tracingComplete" {
                                    return Ok(events);
                                }
                            }
                            Some(_) => {}
                            None => {
                                return Err(EngineError::Disconnected(
                                    "CDP connection closed during tracing".to_string(),
                                ));
                            }
                        }
                    }
                }
            }
        });

        let params = json!({
            "categories": cats.join(","),
            "transferMode": "ReportEvents",
        });
        if let Err(err) = self.conn.call(None, "Tracing.start", Some(params)).await {
            let _ = cancel_tx.send(());
            collector.abort();
            return Err(err);
        }

        *guard = Some(ActiveBrowserTrace {
            collector,
            cancel_tx,
        });
        Ok(())
    }

    async fn browser_stop_tracing(&self) -> Result<Vec<u8>, EngineError> {
        let trace = self.active_trace.lock().await.take().ok_or_else(|| {
            EngineError::coded(
                ErrorCode::InvalidRequest,
                "Must start tracing before stopping".to_string(),
                false,
            )
        })?;
        let ActiveBrowserTrace {
            collector,
            cancel_tx,
        } = trace;

        if let Err(err) = self.conn.call(None, "Tracing.end", None).await {
            let _ = cancel_tx.send(());
            collector.abort();
            return Err(err);
        }

        let events = match tokio::time::timeout(Duration::from_secs(30), collector).await {
            Ok(Ok(Ok(events))) => events,
            Ok(Ok(Err(err))) => return Err(err),
            Ok(Err(join_err)) => {
                return Err(EngineError::Internal(format!(
                    "browser tracing collector task failed: {join_err}"
                )));
            }
            Err(_) => {
                let _ = cancel_tx.send(());
                return Err(EngineError::Internal(
                    "timed out waiting for Tracing.tracingComplete".to_string(),
                ));
            }
        };
        drop(cancel_tx);

        serde_json::to_vec(&json!({ "traceEvents": events }))
            .map_err(|e| EngineError::Internal(format!("failed to serialize trace JSON: {e}")))
    }
}

async fn create_slot_standalone(
    conn: &Arc<CdpConnection>,
    dispatchers: &TelemetryMap,
    download_retry_notify: &Arc<Notify>,
    shutting_down: &Arc<AtomicBool>,
) -> Result<PrewarmedSlot, EngineError> {
    let ctx_res = conn
        .call(
            None,
            "Target.createBrowserContext",
            Some(json!({ "disposeOnDetach": true })),
        )
        .await?;
    let browser_context_id = ctx_res["browserContextId"]
        .as_str()
        .ok_or_else(|| EngineError::Internal("missing browserContextId".into()))?
        .to_string();

    // Downloads are stored (named by guid) in a directory private to this context. The
    // browser handles its commands one at a time, and under parallel test workers each waits
    // its turn: commands that do not depend on each other are sent together, as Playwright does.
    let dir = download_dir(&browser_context_id);
    let _ = std::fs::create_dir_all(&dir);
    let (target_res, download_res) = tokio::join!(
        conn.call(
            None,
            "Target.createTarget",
            Some(json!({
                "url": "about:blank",
                "browserContextId": browser_context_id,
            })),
        ),
        conn.call(
            None,
            "Browser.setDownloadBehavior",
            Some(json!({
                "behavior": "allowAndName",
                "browserContextId": browser_context_id,
                "downloadPath": dir.to_string_lossy(),
                "eventsEnabled": true,
            })),
        ),
    );
    let target_res = target_res?;
    download_res?;
    let target_id = target_res["targetId"]
        .as_str()
        .ok_or_else(|| EngineError::Internal("missing targetId".into()))?
        .to_string();

    let attach_res = conn
        .call(
            None,
            "Target.attachToTarget",
            Some(json!({
                "targetId": target_id,
                "flatten": true,
            })),
        )
        .await?;
    let cdp_session_id = attach_res["sessionId"]
        .as_str()
        .ok_or_else(|| EngineError::Internal("missing sessionId".into()))?
        .to_string();

    let mut telemetry_state = PageTelemetryState::new();
    telemetry_state.init_main_frame(target_id.clone(), cdp_session_id.clone());
    telemetry_state.browser_context_id = browser_context_id.clone();
    let events_tx = telemetry_state.events_tx.clone();
    let telemetry = Arc::new(Mutex::new(telemetry_state));
    dispatchers
        .write()
        .await
        .insert(cdp_session_id.clone(), telemetry.clone());
    let session_rx = conn.subscribe_session(&cdp_session_id);
    spawn_cdp_session_event_router(
        cdp_session_id.clone(),
        session_rx,
        Arc::clone(conn),
        Arc::clone(&telemetry),
        dispatchers.clone(),
        Arc::clone(download_retry_notify),
        Arc::clone(shutting_down),
    );

    let sid = Some(cdp_session_id.as_str());
    let (page, runtime, network, dom, bootstrap, ()) = tokio::join!(
        conn.call(sid, "Page.enable", None),
        conn.call(sid, "Runtime.enable", None),
        conn.call(sid, "Network.enable", None),
        conn.call(sid, "DOM.enable", None),
        conn.call(
            sid,
            "Page.addScriptToEvaluateOnNewDocument",
            Some(json!({ "source": INIT_BOOTSTRAP_JS })),
        ),
        prime_target_activity(conn, &cdp_session_id),
    );
    let init_res = page
        .and(runtime)
        .and(network)
        .and(dom)
        .and(bootstrap);
    if let Err(err) = init_res {
        dispatchers.write().await.remove(&cdp_session_id);
        conn.remove_session(&cdp_session_id);
        return Err(err);
    }

    Ok(PrewarmedSlot {
        browser_context_id,
        target_id,
        cdp_session_id,
        telemetry,
        events_tx,
    })
}

pub struct ChromiumContext {
    conn: Arc<CdpConnection>,
    browser_context_id: String,
    target_id: String,
    cdp_session_id: String,
    telemetry: Arc<Mutex<PageTelemetryState>>,
    events_tx: broadcast::Sender<EngineRawEvent>,
    page_dispatchers: TelemetryMap,
    download_retry_notify: Arc<Notify>,
    shutting_down: Arc<AtomicBool>,
    viewport: Arc<Mutex<ViewportConfig>>,
    owns_browser_context: bool,
    init_scripts: Arc<Mutex<Vec<String>>>,
    extra_headers: Arc<Mutex<BTreeMap<String, String>>>,
    known_targets: Arc<Mutex<HashSet<String>>>,
    context_sessions: Arc<Mutex<HashSet<String>>>,
    origin_seeds: OriginSeedMap,
    target_create_lock: Arc<Mutex<()>>,
    headless: bool,
    binary_path: Arc<Path>,
    /// Permissions granted so far, by origin (`"*"` = every origin): a grant replaces what the
    /// browser holds for that origin, so each call re-sends the accumulated list, as Playwright does.
    permissions: Arc<Mutex<BTreeMap<String, Vec<String>>>>,
    ignore_https_errors: bool,
    offline: Arc<AtomicBool>,
    geolocation: Arc<Mutex<Option<GeolocationSpec>>>,
    is_mobile: bool,
    has_touch: bool,
    user_agent: Option<String>,
    http_credentials: Option<HttpCredentialsSpec>,
    javascript_enabled: bool,
}

/// Playwright permission name to the CDP `PermissionType`s it grants (Playwright 1.65).
fn cdp_permission_types(name: &str) -> Option<&'static [&'static str]> {
    Some(match name {
        "geolocation" => &["geolocation"],
        "midi" => &["midi"],
        "notifications" => &["notifications"],
        "camera" => &["videoCapture"],
        "microphone" => &["audioCapture"],
        "background-sync" => &["backgroundSync"],
        "ambient-light-sensor" | "accelerometer" | "gyroscope" | "magnetometer" => &["sensors"],
        "clipboard-read" => &["clipboardReadWrite"],
        "clipboard-write" => &["clipboardSanitizedWrite"],
        "payment-handler" => &["paymentHandler"],
        "midi-sysex" => &["midiSysex"],
        "storage-access" => &["storageAccess"],
        "local-fonts" => &["localFonts"],
        "local-network-access" => &["localNetworkAccess", "localNetwork", "loopbackNetwork"],
        "screen-wake-lock" => &["wakeLockScreen"],
        _ => return None,
    })
}

impl ChromiumContext {
    async fn all_context_and_oopif_sessions(&self) -> Vec<String> {
        let mut page_sids: Vec<String> = self.context_sessions.lock().await.iter().cloned().collect();
        if !page_sids.contains(&self.cdp_session_id) {
            page_sids.push(self.cdp_session_id.clone());
        }
        let page_states: Vec<Arc<Mutex<PageTelemetryState>>> = {
            let disp = self.page_dispatchers.read().await;
            page_sids
                .iter()
                .filter_map(|sid| disp.get(sid).cloned())
                .collect()
        };
        let mut all = page_sids;
        for st in page_states {
            let oopifs: Vec<String> = st.lock().await.oopif_sessions.keys().cloned().collect();
            for osid in oopifs {
                if !all.contains(&osid) {
                    all.push(osid);
                }
            }
        }
        all
    }

    async fn apply_viewport(&self, vp: &ViewportConfig) -> Result<(), EngineError> {
        self.conn
            .call(
                Some(&self.cdp_session_id),
                "Emulation.setDeviceMetricsOverride",
                Some(json!({
                    "width": vp.width,
                    "height": vp.height,
                    "deviceScaleFactor": vp.device_scale_factor,
                    "mobile": self.is_mobile,
                })),
            )
            .await?;
        Ok(())
    }

    async fn attach_existing_target(&self, target_id: String) -> Result<Box<dyn EngineContext>, EngineError> {
        Ok(Box::new(self.attach_existing_chromium_target(target_id).await?))
    }

    async fn attach_existing_chromium_target(
        &self,
        target_id: String,
    ) -> Result<ChromiumContext, EngineError> {
        let attach_res = self
            .conn
            .call(
                None,
                "Target.attachToTarget",
                Some(json!({
                    "targetId": target_id,
                    "flatten": true,
                })),
            )
            .await?;
        let cdp_session_id = attach_res["sessionId"]
            .as_str()
            .ok_or_else(|| EngineError::Internal("missing child sessionId".into()))?
            .to_string();

        let mut telemetry_state = PageTelemetryState::new();
        telemetry_state.origin_seeds = Some(Arc::clone(&self.origin_seeds));
        telemetry_state.init_main_frame(target_id.clone(), cdp_session_id.clone());
        telemetry_state.browser_context_id = self.browser_context_id.clone();
        telemetry_state.http_credentials = self.http_credentials.clone();
        telemetry_state.active_fetch_params = self
            .http_credentials
            .as_ref()
            .map(fetch_enable_params_for_auth);
        telemetry_state.context_init_scripts = Some(Arc::clone(&self.init_scripts));
        telemetry_state.context_extra_headers = Some(Arc::clone(&self.extra_headers));
        telemetry_state.context_offline = Some(Arc::clone(&self.offline));
        telemetry_state.context_geolocation = Some(Arc::clone(&self.geolocation));
        telemetry_state.has_touch = self.has_touch;
        telemetry_state.ignore_https_errors = self.ignore_https_errors;
        telemetry_state.user_agent = self.user_agent.clone();
        telemetry_state.javascript_enabled = self.javascript_enabled;
        let events_tx = telemetry_state.events_tx.clone();
        let telemetry = Arc::new(Mutex::new(telemetry_state));
        self.page_dispatchers
            .write()
            .await
            .insert(cdp_session_id.clone(), telemetry.clone());
        self.context_sessions
            .lock()
            .await
            .insert(cdp_session_id.clone());
        let session_rx = self.conn.subscribe_session(&cdp_session_id);
        spawn_cdp_session_event_router(
            cdp_session_id.clone(),
            session_rx,
            Arc::clone(&self.conn),
            Arc::clone(&telemetry),
            self.page_dispatchers.clone(),
            Arc::clone(&self.download_retry_notify),
            Arc::clone(&self.shutting_down),
        );

        for domain in ["Page.enable", "Runtime.enable", "Network.enable", "DOM.enable"] {
            if let Err(err) = self.conn.call(Some(&cdp_session_id), domain, None).await {
                self.page_dispatchers.write().await.remove(&cdp_session_id);
                self.context_sessions.lock().await.remove(&cdp_session_id);
                self.conn.remove_session(&cdp_session_id);
                return Err(err);
            }
        }
        if let Err(err) = self
            .conn
            .call(
                Some(&cdp_session_id),
                "Page.addScriptToEvaluateOnNewDocument",
                Some(json!({ "source": INIT_BOOTSTRAP_JS })),
            )
            .await
        {
            self.page_dispatchers.write().await.remove(&cdp_session_id);
            self.context_sessions.lock().await.remove(&cdp_session_id);
            self.conn.remove_session(&cdp_session_id);
            return Err(err);
        }
        prime_target_activity(&self.conn, &cdp_session_id).await;

        let scripts = self.init_scripts.lock().await.clone();
        for sc in scripts {
            let _ = self
                .conn
                .call(
                    Some(&cdp_session_id),
                    "Page.addScriptToEvaluateOnNewDocument",
                    Some(json!({ "source": sc })),
                )
                .await;
        }

        let pending_seeds: Vec<(String, String)> = {
            self.origin_seeds
                .lock()
                .await
                .iter()
                .map(|(origin, entry)| (origin.clone(), entry.script.clone()))
                .collect()
        };
        for (origin, sc) in pending_seeds {
            if let Ok(res) = self
                .conn
                .call(
                    Some(&cdp_session_id),
                    "Page.addScriptToEvaluateOnNewDocument",
                    Some(json!({ "source": sc })),
                )
                .await
            {
                if let Some(id) = res["identifier"].as_str() {
                    if let Some(entry) = self.origin_seeds.lock().await.get_mut(&origin) {
                        entry
                            .registered
                            .push((cdp_session_id.clone(), id.to_string()));
                    } else {
                        let _ = self
                            .conn
                            .call(
                                Some(&cdp_session_id),
                                "Page.removeScriptToEvaluateOnNewDocument",
                                Some(json!({ "identifier": id })),
                            )
                            .await;
                    }
                }
            }
        }

        let headers = merge_always_auth_headers(
            &*self.extra_headers.lock().await,
            self.http_credentials.as_ref(),
        );
        if !headers.is_empty() {
            let _ = self
                .conn
                .call(
                    Some(&cdp_session_id),
                    "Network.setExtraHTTPHeaders",
                    Some(json!({ "headers": headers })),
                )
                .await;
        }
        if self.offline.load(Ordering::Relaxed) {
            let _ = self
                .conn
                .call(
                    Some(&cdp_session_id),
                    "Network.emulateNetworkConditions",
                    Some(json!({
                        "offline": true,
                        "latency": 0,
                        "downloadThroughput": -1,
                        "uploadThroughput": -1,
                    })),
                )
                .await;
        }
        if let Some(geo) = self.geolocation.lock().await.clone() {
            let _ = self
                .conn
                .call(
                    Some(&cdp_session_id),
                    "Emulation.setGeolocationOverride",
                    Some(json!({
                        "latitude": geo.latitude,
                        "longitude": geo.longitude,
                        "accuracy": geo.accuracy.unwrap_or(0.0),
                    })),
                )
                .await;
        }
        if self.has_touch {
            let _ = self
                .conn
                .call(
                    Some(&cdp_session_id),
                    "Emulation.setTouchEmulationEnabled",
                    Some(json!({ "enabled": true, "maxTouchPoints": 1 })),
                )
                .await;
        }
        if let Some(ref ua) = self.user_agent {
            let _ = self
                .conn
                .call(
                    Some(&cdp_session_id),
                    "Emulation.setUserAgentOverride",
                    Some(json!({ "userAgent": ua })),
                )
                .await;
        }
        if let Some(ref creds) = self.http_credentials {
            let _ = self
                .conn
                .call(
                    Some(&cdp_session_id),
                    "Fetch.enable",
                    Some(fetch_enable_params_for_auth(creds)),
                )
                .await;
        }
        if self.ignore_https_errors {
            let _ = self
                .conn
                .call(
                    Some(&cdp_session_id),
                    "Security.setIgnoreCertificateErrors",
                    Some(json!({ "ignore": true })),
                )
                .await;
        }
        if !self.javascript_enabled {
            let _ = self
                .conn
                .call(
                    Some(&cdp_session_id),
                    "Emulation.setScriptExecutionDisabled",
                    Some(json!({ "value": true })),
                )
                .await;
        }

        let vp = self.viewport.lock().await.clone();
        let child = ChromiumContext {
            conn: self.conn.clone(),
            browser_context_id: self.browser_context_id.clone(),
            target_id,
            cdp_session_id,
            telemetry,
            events_tx,
            page_dispatchers: self.page_dispatchers.clone(),
            download_retry_notify: Arc::clone(&self.download_retry_notify),
            shutting_down: Arc::clone(&self.shutting_down),
            viewport: Arc::new(Mutex::new(vp.clone())),
            owns_browser_context: false,
            init_scripts: Arc::clone(&self.init_scripts),
            extra_headers: Arc::clone(&self.extra_headers),
            known_targets: Arc::clone(&self.known_targets),
            context_sessions: Arc::clone(&self.context_sessions),
            origin_seeds: Arc::clone(&self.origin_seeds),
            target_create_lock: Arc::clone(&self.target_create_lock),
            headless: self.headless,
            binary_path: Arc::clone(&self.binary_path),
            permissions: Arc::clone(&self.permissions),
            ignore_https_errors: self.ignore_https_errors,
            offline: Arc::clone(&self.offline),
            geolocation: Arc::clone(&self.geolocation),
            is_mobile: self.is_mobile,
            has_touch: self.has_touch,
            user_agent: self.user_agent.clone(),
            http_credentials: self.http_credentials.clone(),
            javascript_enabled: self.javascript_enabled,
        };
        let _ = child.apply_viewport(&vp).await;
        Ok(child)
    }

    /// Event-driven initial popup navigation settle:
    /// - If the popup already committed a non-blank URL and reached `readyState == "complete"`,
    ///   returns immediately.
    /// - If the popup is at `about:blank` with no visible pending navigation URL (`target_url`)
    ///   and no in-flight requests, waits only a brief 60ms event grace window for a synchronous
    ///   or microtask-scheduled `w.location = ...` navigation so genuine `window.open('about:blank')`
    ///   popups return promptly (~60ms instead of stalling 1,200ms).
    /// - Once a navigation is detected, awaits CDP lifecycle events (`Page.loadEventFired`,
    ///   `Page.frameStoppedLoading`, `Page.frameNavigated`) up to `min(outer_deadline, 1200ms)`.
    async fn settle_popup_initial_navigation(
        &self,
        child: &ChromiumContext,
        initial_target_url: &str,
        outer_deadline: tokio::time::Instant,
    ) {
        let now = tokio::time::Instant::now();
        let nav_deadline = (now + Duration::from_millis(1200)).min(outer_deadline);
        if nav_deadline <= now {
            return;
        }
        let Ok(page) = child.primary_page().await else {
            return;
        };
        let mut rx = child.conn.subscribe_session(&child.cdp_session_id);

        let probe_state = || async {
            let rem = nav_deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                return None;
            }
            let budget = rem.min(Duration::from_millis(350));
            tokio::time::timeout(
                budget,
                page.eval_json(
                    "({ u: String(window.location.href || ''), r: String(document.readyState || '') })",
                    false,
                ),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .map(|v| {
                (
                    v["u"].as_str().unwrap_or_default().to_string(),
                    v["r"].as_str().unwrap_or_default().to_string(),
                )
            })
        };

        let is_non_blank = |u: &str| !u.is_empty() && u != "about:blank";

        let (mut cur_url, mut cur_rs) = probe_state().await.unwrap_or_default();
        if is_non_blank(&cur_url) && cur_rs == "complete" {
            return;
        }

        let mut nav_expected = is_non_blank(initial_target_url)
            || is_non_blank(&cur_url)
            || (!cur_rs.is_empty() && cur_rs != "complete")
            || !child.telemetry.lock().await.in_flight.is_empty();

        if !nav_expected {
            let grace_deadline =
                (tokio::time::Instant::now() + Duration::from_millis(60)).min(nav_deadline);
            while tokio::time::Instant::now() < grace_deadline {
                match tokio::time::timeout_at(grace_deadline, rx.recv()).await {
                    Ok(Some(ev)) => {
                        if matches!(
                            ev.method.as_str(),
                            "Page.frameRequestedNavigation"
                                | "Page.frameStartedLoading"
                                | "Page.frameNavigated"
                                | "Page.navigatedWithinDocument"
                                | "Network.requestWillBeSent"
                        ) {
                            nav_expected = true;
                            break;
                        }
                        if matches!(
                            ev.method.as_str(),
                            "Target.detachedFromTarget"
                                | "Inspector.detached"
                                | "Inspector.targetCrashed"
                        ) {
                            return;
                        }
                    }
                    Ok(None) => return,
                    Err(_) => break,
                }
            }
            if !nav_expected {
                let target_visible_url = child
                    .conn
                    .call_with_timeout(
                        None,
                        "Target.getTargetInfo",
                        Some(json!({ "targetId": child.target_id })),
                        Duration::from_millis(150),
                    )
                    .await
                    .ok()
                    .and_then(|v| v["targetInfo"]["url"].as_str().map(ToString::to_string))
                    .unwrap_or_default();
                nav_expected = is_non_blank(&target_visible_url)
                    || !child.telemetry.lock().await.in_flight.is_empty();
            }
            if !nav_expected {
                return;
            }
        }

        while tokio::time::Instant::now() < nav_deadline {
            let wait_step = nav_deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .min(Duration::from_millis(200));
            let mut should_probe = false;
            match tokio::time::timeout(wait_step, rx.recv()).await {
                Ok(Some(ev)) => {
                    if matches!(
                        ev.method.as_str(),
                        "Target.detachedFromTarget"
                            | "Inspector.detached"
                            | "Inspector.targetCrashed"
                    ) {
                        return;
                    }
                    if matches!(
                        ev.method.as_str(),
                        "Page.loadEventFired"
                            | "Page.frameStoppedLoading"
                            | "Page.frameNavigated"
                            | "Page.navigatedWithinDocument"
                    ) {
                        should_probe = true;
                    }
                }
                Ok(None) => return,
                Err(_) => {
                    should_probe = true;
                }
            }
            if should_probe {
                if let Some((u, rs)) = probe_state().await {
                    cur_url = u;
                    cur_rs = rs;
                    if is_non_blank(&cur_url) && cur_rs == "complete" {
                        return;
                    }
                }
            }
        }
    }
}

#[async_trait]
impl EngineContext for ChromiumContext {
    fn context_id(&self) -> &str {
        &self.browser_context_id
    }

    async fn primary_page(&self) -> Result<Box<dyn EnginePage>, EngineError> {
        Ok(Box::new(ChromiumPage {
            conn: self.conn.clone(),
            target_id: self.target_id.clone(),
            cdp_session_id: self.cdp_session_id.clone(),
            telemetry: self.telemetry.clone(),
            events_tx: self.events_tx.clone(),
            viewport: self.viewport.clone(),
            headless: self.headless,
            binary_path: Arc::clone(&self.binary_path),
            mouse: std::sync::Mutex::new(MouseState::default()),
            browser_context_id: self.browser_context_id.clone(),
            raw_sessions: Mutex::new(HashMap::new()),
            is_mobile: self.is_mobile,
            user_agent: self.user_agent.clone(),
            http_credentials: self.http_credentials.clone(),
            javascript_enabled: self.javascript_enabled,
            screencast_task: Mutex::new(None),
            handles: Mutex::new(CdpHandleRegistry::default()),
        }))
    }

    async fn set_cookies(&self, cookies: Vec<CookieRecord>) -> Result<(), EngineError> {
        if cookies.is_empty() {
            return Ok(());
        }
        let cdp_cookies: Vec<Value> = cookies
            .into_iter()
            .map(|c| {
                let mut obj = json!({
                    "name": c.name,
                    "value": c.value,
                    "httpOnly": c.http_only,
                    "secure": c.secure,
                });
                if let Some(ref u) = c.url {
                    obj["url"] = json!(u);
                } else {
                    obj["domain"] = json!(c.domain);
                    obj["path"] = json!(c.path);
                }
                if let Some(exp) = c.expires {
                    obj["expires"] = json!(exp);
                }
                if let Some(ss) = c.same_site {
                    if !ss.eq_ignore_ascii_case("none") || c.secure {
                        obj["sameSite"] = json!(ss);
                    }
                }
                obj
            })
            .collect();

        self.conn
            .call(
                None,
                "Storage.setCookies",
                Some(json!({
                    "browserContextId": self.browser_context_id,
                    "cookies": cdp_cookies,
                })),
            )
            .await?;
        Ok(())
    }

    async fn get_cookies(&self) -> Result<Vec<CookieRecord>, EngineError> {
        let res = self
            .conn
            .call(
                None,
                "Storage.getCookies",
                Some(json!({ "browserContextId": self.browser_context_id })),
            )
            .await?;
        let Some(arr) = res["cookies"].as_array() else {
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(arr.len());
        for c in arr {
            out.push(CookieRecord {
                name: c["name"].as_str().unwrap_or_default().to_string(),
                value: c["value"].as_str().unwrap_or_default().to_string(),
                url: None,
                domain: c["domain"].as_str().unwrap_or_default().to_string(),
                path: c["path"].as_str().unwrap_or("/").to_string(),
                expires: c["expires"].as_f64().filter(|&e| e > 0.0),
                http_only: c["httpOnly"].as_bool().unwrap_or(false),
                secure: c["secure"].as_bool().unwrap_or(false),
                same_site: c["sameSite"].as_str().map(ToString::to_string),
            });
        }
        Ok(out)
    }

    async fn add_init_script(&self, script: &str) -> Result<(), EngineError> {
        self.init_scripts.lock().await.push(script.to_string());
        let sids = self.all_context_and_oopif_sessions().await;
        for sid in sids {
            let res = self
                .conn
                .call(
                    Some(&sid),
                    "Page.addScriptToEvaluateOnNewDocument",
                    Some(json!({ "source": script })),
                )
                .await;
            if sid == self.cdp_session_id {
                res?;
            }
        }
        Ok(())
    }

    async fn seed_storage_origins(
        &self,
        origins: Vec<(String, Vec<(String, String)>)>,
    ) -> Result<(), EngineError> {
        let sids = self.all_context_and_oopif_sessions().await;
        for (raw_origin, entries) in origins {
            if entries.is_empty() {
                continue;
            }
            let norm_origin =
                extract_url_origin(&raw_origin).unwrap_or_else(|| raw_origin.trim().to_string());
            let entries_json = serde_json::to_string(
                &entries
                    .iter()
                    .map(|(name, value)| json!({ "name": name, "value": value }))
                    .collect::<Vec<_>>(),
            )
            .map_err(|e| EngineError::Internal(e.to_string()))?;
            let origin_json = serde_json::to_string(&norm_origin)
                .map_err(|e| EngineError::Internal(e.to_string()))?;
            let js = format!(
                "(() => {{ try {{ if (window.location.origin === {origin_json}) {{ for (const item of {entries_json}) {{ window.localStorage.setItem(item.name, item.value); }} }} }} catch (_) {{}} }})();"
            );
            let mut registered = Vec::new();
            for sid in &sids {
                if let Some(id) = self
                    .conn
                    .call(
                        Some(sid),
                        "Page.addScriptToEvaluateOnNewDocument",
                        Some(json!({ "source": &js })),
                    )
                    .await
                    .ok()
                    .and_then(|res| res["identifier"].as_str().map(str::to_string))
                {
                    registered.push((sid.clone(), id));
                }
            }
            self.origin_seeds.lock().await.insert(
                norm_origin,
                PendingOriginSeed {
                    script: js,
                    registered,
                },
            );
        }
        Ok(())
    }

    async fn set_extra_headers(&self, headers: BTreeMap<String, String>) -> Result<(), EngineError> {
        *self.extra_headers.lock().await = headers.clone();
        let effective = merge_always_auth_headers(&headers, self.http_credentials.as_ref());
        let sids = self.all_context_and_oopif_sessions().await;
        for sid in sids {
            let res = self
                .conn
                .call(
                    Some(&sid),
                    "Network.setExtraHTTPHeaders",
                    Some(json!({ "headers": &effective })),
                )
                .await;
            if sid == self.cdp_session_id {
                res?;
            }
        }
        Ok(())
    }

    async fn set_offline(&self, offline: bool) -> Result<(), EngineError> {
        self.offline.store(offline, Ordering::Relaxed);
        let sids = self.all_context_and_oopif_sessions().await;
        for sid in sids {
            let res = self
                .conn
                .call(
                    Some(&sid),
                    "Network.emulateNetworkConditions",
                    Some(json!({
                        "offline": offline,
                        "latency": 0,
                        "downloadThroughput": -1,
                        "uploadThroughput": -1,
                    })),
                )
                .await;
            if sid == self.cdp_session_id {
                res?;
            }
        }
        Ok(())
    }

    async fn set_geolocation(&self, geolocation: Option<GeolocationSpec>) -> Result<(), EngineError> {
        *self.geolocation.lock().await = geolocation.clone();
        let sids = self.all_context_and_oopif_sessions().await;
        for sid in sids {
            let res = match &geolocation {
                Some(geo) => {
                    self.conn
                        .call(
                            Some(&sid),
                            "Emulation.setGeolocationOverride",
                            Some(json!({
                                "latitude": geo.latitude,
                                "longitude": geo.longitude,
                                "accuracy": geo.accuracy.unwrap_or(0.0),
                            })),
                        )
                        .await
                }
                None => {
                    self.conn
                        .call(Some(&sid), "Emulation.clearGeolocationOverride", None)
                        .await
                }
            };
            if sid == self.cdp_session_id {
                res?;
            }
        }
        Ok(())
    }

    async fn grant_permissions(
        &self,
        permissions: &[String],
        origin: Option<&str>,
    ) -> Result<(), EngineError> {
        let key = origin.unwrap_or("*").to_string();
        let mut held = self.permissions.lock().await;
        let mut list = held.get(&key).cloned().unwrap_or_default();
        for p in permissions {
            if !list.contains(p) {
                list.push(p.clone());
            }
        }
        let mut protocol: Vec<&str> = Vec::new();
        for p in &list {
            let types = cdp_permission_types(p).ok_or_else(|| {
                EngineError::coded(ErrorCode::InvalidRequest, format!("Unknown permission: {p}"), false)
            })?;
            protocol.extend_from_slice(types);
        }
        let mut params = json!({
            "browserContextId": self.browser_context_id,
            "permissions": protocol,
        });
        if origin.is_some() {
            params["origin"] = json!(key);
        }
        let first = self
            .conn
            .call(None, "Browser.grantPermissions", Some(params.clone()))
            .await;
        if first.is_err() && list.iter().any(|p| p == "local-network-access") {
            // Older Chromium builds only know `localNetworkAccess`.
            let fallback: Vec<&str> = list
                .iter()
                .flat_map(|p| {
                    if p == "local-network-access" {
                        &["localNetworkAccess"][..]
                    } else {
                        cdp_permission_types(p).unwrap_or(&[])
                    }
                })
                .copied()
                .collect();
            params["permissions"] = json!(fallback);
            self.conn.call(None, "Browser.grantPermissions", Some(params)).await?;
        } else {
            first?;
        }
        held.insert(key, list);
        Ok(())
    }

    async fn clear_permissions(&self) -> Result<(), EngineError> {
        self.conn
            .call(
                None,
                "Browser.resetPermissions",
                Some(json!({ "browserContextId": self.browser_context_id })),
            )
            .await?;
        self.permissions.lock().await.clear();
        Ok(())
    }

    async fn clear_cookies(&self) -> Result<(), EngineError> {
        self.conn
            .call(
                None,
                "Storage.clearCookies",
                Some(json!({ "browserContextId": self.browser_context_id })),
            )
            .await?;
        Ok(())
    }

    async fn new_page_context(&self) -> Result<Box<dyn EngineContext>, EngineError> {
        let _create_guard = self.target_create_lock.lock().await;
        let target_res = self
            .conn
            .call(
                None,
                "Target.createTarget",
                Some(json!({
                    "url": "about:blank",
                    "browserContextId": self.browser_context_id,
                })),
            )
            .await?;
        let target_id = target_res["targetId"]
            .as_str()
            .ok_or_else(|| EngineError::Internal("missing child targetId".into()))?
            .to_string();
        self.known_targets.lock().await.insert(target_id.clone());
        drop(_create_guard);
        self.attach_existing_target(target_id).await
    }

    async fn claim_popup_context(
        &self,
        timeout_ms: u64,
    ) -> Result<Option<Box<dyn EngineContext>>, EngineError> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let found_target = {
                let _create_guard = self.target_create_lock.lock().await;
                let res = self
                    .conn
                    .call_with_timeout(None, "Target.getTargets", None, Duration::from_secs(5))
                    .await?;
                if let Some(list) = res["targetInfos"].as_array() {
                    let mut known = self.known_targets.lock().await;
                    let mut opener_match: Option<(String, String)> = None;
                    let mut ctx_match: Option<(String, String)> = None;
                    for info in list {
                        let ttype = info["type"].as_str().unwrap_or("");
                        let bctx = info["browserContextId"].as_str().unwrap_or("");
                        let tid = info["targetId"].as_str().unwrap_or("");
                        let turl = info["url"].as_str().unwrap_or("");
                        if ttype == "page"
                            && bctx == self.browser_context_id
                            && !tid.is_empty()
                            && !known.contains(tid)
                        {
                            if info["openerId"].as_str() == Some(&self.target_id) {
                                opener_match = Some((tid.to_string(), turl.to_string()));
                                break;
                            }
                            if ctx_match.is_none() {
                                ctx_match = Some((tid.to_string(), turl.to_string()));
                            }
                        }
                    }
                    let chosen = opener_match.or(ctx_match);
                    if let Some((ref tid, _)) = chosen {
                        known.insert(tid.clone());
                    }
                    chosen
                } else {
                    None
                }
            };

            if let Some((tid, initial_target_url)) = found_target {
                match self.attach_existing_chromium_target(tid.clone()).await {
                    Ok(child) => {
                        self.settle_popup_initial_navigation(
                            &child,
                            &initial_target_url,
                            deadline,
                        )
                        .await;
                        return Ok(Some(Box::new(child)));
                    }
                    Err(_) => {
                        self.known_targets.lock().await.remove(&tid);
                    }
                }
            }

            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    async fn dispose(&self) -> Result<(), EngineError> {
        let dispose_timeout = Duration::from_secs(5);
        let (pending_dialog_sids, oopif_sids) = {
            let mut guard = self.telemetry.lock().await;
            guard.intercept_dialogs = false;
            guard.dialog_queue.clear();
            guard.intercept_file_chooser = false;
            guard.file_chooser_queue.clear();
            guard.file_choosers.clear();
            guard.file_chooser_order.clear();
            guard.exposed_bindings.clear();
            guard.binding_queue.clear();
            guard.pending_bindings.clear();
            guard.pending_binding_order.clear();
            guard.workers.clear();
            guard.service_worker_sessions.clear();
            let dlg_sids: Vec<String> = guard.pending_dialogs.drain(..).map(|(_, s)| s).collect();
            let oopifs: Vec<String> = guard.oopif_sessions.drain().map(|(s, _)| s).collect();
            (dlg_sids, oopifs)
        };
        for dlg_sid in pending_dialog_sids {
            let _ = self
                .conn
                .call_with_timeout(
                    Some(&dlg_sid),
                    "Page.handleJavaScriptDialog",
                    Some(json!({ "accept": false })),
                    dispose_timeout,
                )
                .await;
        }
        self.context_sessions
            .lock()
            .await
            .remove(&self.cdp_session_id);
        {
            let mut disp = self.page_dispatchers.write().await;
            disp.remove(&self.cdp_session_id);
            for sid in &oopif_sids {
                disp.remove(sid);
            }
        }
        self.conn.remove_session(&self.cdp_session_id);
        for sid in &oopif_sids {
            self.conn.remove_session(sid);
        }
        let _ = self
            .conn
            .call_with_timeout(
                None,
                "Target.closeTarget",
                Some(json!({ "targetId": self.target_id })),
                dispose_timeout,
            )
            .await;
        if self.owns_browser_context {
            let _ = std::fs::remove_dir_all(download_dir(&self.browser_context_id));
            let _ = std::fs::remove_dir(download_root());
            let _ = self
                .conn
                .call_with_timeout(
                    None,
                    "Target.disposeBrowserContext",
                    Some(json!({ "browserContextId": self.browser_context_id })),
                    dispose_timeout,
                )
                .await;
        }
        Ok(())
    }
}

/// Reads the per-session CDP stream: the transport queues an event before it resolves any later
/// reply, so after the epilogue round-trip every navigation the action requested is already here.
struct CdpNavigationSignals<'a> {
    page: &'a ChromiumPage,
    rx: mpsc::UnboundedReceiver<CdpEvent>,
}

/// Follows one input action's navigation through the raw CDP events of its page (`session`,
/// whose main frame has the target's id, `main`).
struct MainFrameNavigation<'a> {
    session: &'a str,
    main: &'a str,
    /// The frame started loading after the latest request: its `frameStoppedLoading` now ends
    /// that navigation (and not a load that was already running before it).
    started: bool,
    /// Id of the latest main-frame document request: its failure aborts the navigation (as
    /// Playwright's, for the frame's pending document; an earlier one was replaced).
    document: Option<String>,
}

impl MainFrameNavigation<'_> {
    fn signal(&mut self, ev: &CdpEvent) -> Option<NavigationSignal> {
        let p = &ev.params;
        let on_main = |id: &Value| id.as_str() == Some(self.main);
        let Some(session) = ev.session_id.as_deref() else {
            // Browser-level events.
            return match ev.method.as_str() {
                "Browser.downloadWillBegin" if on_main(&p["frameId"]) => Some(NavigationSignal::Ended),
                "Target.detachedFromTarget" if p["sessionId"].as_str() == Some(self.session) => {
                    Some(NavigationSignal::Ended)
                }
                _ => None,
            };
        };
        if session != self.session {
            return None;
        }
        match ev.method.as_str() {
            // Playwright counts only navigations of the frame itself (not new tabs or windows).
            "Page.frameRequestedNavigation"
                if on_main(&p["frameId"]) && p["disposition"].as_str().unwrap_or("currentTab") == "currentTab" =>
            {
                self.started = false;
                Some(NavigationSignal::Requested)
            }
            "Page.frameStartedLoading" if on_main(&p["frameId"]) => {
                self.started = true;
                None
            }
            "Network.requestWillBeSent" if p["type"].as_str() == Some("Document") && on_main(&p["frameId"]) => {
                if let Some(id) = p["requestId"].as_str() {
                    self.document = Some(id.to_string());
                }
                None
            }
            // A 204, a refused or cancelled navigation: no new document.
            "Network.loadingFailed" if p["requestId"].as_str().is_some() && p["requestId"].as_str() == self.document.as_deref() => {
                Some(NavigationSignal::Ended)
            }
            "Page.frameNavigated" if p["frame"]["parentId"].is_null() => {
                let url = p["frame"]["url"].as_str().unwrap_or_default();
                let fragment = p["frame"]["urlFragment"].as_str().unwrap_or_default();
                Some(NavigationSignal::Committed(format!("{url}{fragment}")))
            }
            "Page.navigatedWithinDocument" if on_main(&p["frameId"]) => Some(NavigationSignal::Committed(
                p["url"].as_str().unwrap_or_default().to_string(),
            )),
            "Page.frameStoppedLoading" if self.started && on_main(&p["frameId"]) => Some(NavigationSignal::Ended),
            // A JS dialog (especially `beforeunload`) blocks or cancels the scheduled navigation;
            // Playwright releases the action's navigation wait when a dialog opens or is dismissed (#202).
            "Page.javascriptDialogOpening" => Some(NavigationSignal::Ended),
            "Page.javascriptDialogClosed" if p["result"].as_bool() == Some(false) => {
                Some(NavigationSignal::Ended)
            }
            "Page.downloadWillBegin" if on_main(&p["frameId"]) => Some(NavigationSignal::Ended),
            "Inspector.detached" | "Inspector.targetCrashed" => Some(NavigationSignal::Ended),
            _ => None,
        }
    }
}

async fn await_cdp_requested_navigation(
    rx: &mut mpsc::UnboundedReceiver<CdpEvent>,
    deadline: tokio::time::Instant,
    mut classify: impl FnMut(&CdpEvent) -> Option<NavigationSignal> + Send,
) -> Result<Option<String>, EngineError> {
    let mut pending = false;
    let mut committed = None;
    let mut apply = |signal: Option<NavigationSignal>, pending: &mut bool| match signal {
        Some(NavigationSignal::Requested) => *pending = true,
        Some(NavigationSignal::Committed(url)) => {
            *pending = false;
            committed = Some(url);
        }
        Some(NavigationSignal::Ended) => *pending = false,
        None => {}
    };
    while let Ok(ev) = rx.try_recv() {
        apply(classify(&ev), &mut pending);
    }
    while pending {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(ev)) => apply(classify(&ev), &mut pending),
            // Target detached or connection closed: nothing left to wait for.
            Ok(None) => break,
            Err(_) => {
                return Err(EngineError::coded(
                    ErrorCode::NavigationTimeout,
                    "waiting for scheduled navigations to finish: the action ran, then the \
                     navigation it started did not commit in time",
                    false,
                ))
            }
        }
    }
    Ok(committed)
}

#[async_trait]
impl NavigationSignals for CdpNavigationSignals<'_> {
    async fn wait(mut self: Box<Self>, deadline: tokio::time::Instant) -> Result<Option<String>, EngineError> {
        let page = self.page;
        // Playwright's Chromium `inputActionEpilogue`.
        let _ = page
            .conn
            .call_with_timeout(
                Some(&page.cdp_session_id),
                "Page.enable",
                None,
                ChromiumPage::call_budget(deadline),
            )
            .await;
        let mut nav = MainFrameNavigation {
            session: &page.cdp_session_id,
            main: &page.target_id,
            started: false,
            document: None,
        };
        await_cdp_requested_navigation(&mut self.rx, deadline, |ev| nav.signal(ev)).await
    }
}

struct CdpHitGuard<'a> {
    page: &'a ChromiumPage,
    rx: mpsc::UnboundedReceiver<CdpEvent>,
}

impl CdpHitGuard<'_> {
    /// Resolves once the page started a navigation or opened a dialog. Either way the click's
    /// events reached the page (a blocked click does neither), and a question to the page would
    /// wait: Chromium holds page commands while a navigation is pending, and a dialog blocks
    /// its scripts.
    async fn page_reacted(&mut self) {
        let session = self.page.cdp_session_id.as_str();
        let main = self.page.target_id.as_str();
        while let Some(ev) = self.rx.recv().await {
            if ev.session_id.as_deref() == Some(session) {
                let on_main = ev.params["frameId"].as_str() == Some(main);
                match ev.method.as_str() {
                    "Page.frameRequestedNavigation" | "Page.frameStartedLoading" if on_main => return,
                    "Page.javascriptDialogOpening" => return,
                    _ => {}
                }
            }
        }
    }
}

#[async_trait]
impl HitGuard for CdpHitGuard<'_> {
    async fn finish(mut self: Box<Self>) -> HitTarget {
        let page = self.page;
        let stop = page.eval_internal_json(playright_engine::HIT_GUARD_STOP_JS, false);
        // The stop is polled first, so that it is sent even when the page already reacted: a
        // guard left in the page would judge a later click against this element.
        tokio::select! {
            biased;
            answer = stop => HitTarget::from_stop(answer),
            _ = self.page_reacted() => HitTarget::Reached,
            _ = tokio::time::sleep(playright_engine::HIT_GUARD_STOP_BUDGET) => HitTarget::Reached,
        }
    }
}

pub struct ChromiumPage {
    conn: Arc<CdpConnection>,
    target_id: String,
    cdp_session_id: String,
    telemetry: Arc<Mutex<PageTelemetryState>>,
    events_tx: broadcast::Sender<EngineRawEvent>,
    viewport: Arc<Mutex<ViewportConfig>>,
    #[allow(dead_code)]
    headless: bool,
    binary_path: Arc<Path>,
    /// Pointer position and held buttons, shared by `mouse.move/down/up` and every action that
    /// moves the pointer (as Playwright's `Mouse` does).
    mouse: std::sync::Mutex<MouseState>,
    browser_context_id: String,
    /// Raw sessions a test attached to this page (`browserContext.newCDPSession`), by id.
    raw_sessions: Mutex<HashMap<String, Arc<RawCdpSession>>>,
    is_mobile: bool,
    user_agent: Option<String>,
    http_credentials: Option<HttpCredentialsSpec>,
    javascript_enabled: bool,
    screencast_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Tracked CDP remote object handles (`objectId` -> owning session/frame), bounded to `MAX_TRACKED_HANDLES`.
    handles: Mutex<CdpHandleRegistry>,
}

const MAX_TRACKED_HANDLES: usize = 2048;

#[derive(Debug, Clone)]
struct TrackedCdpHandle {
    cdp_session_id: String,
    frame_id: Option<String>,
}

#[derive(Default)]
struct CdpHandleRegistry {
    handles: HashMap<String, TrackedCdpHandle>,
    order: VecDeque<String>,
}

/// Most events a raw CDP session keeps for its reader; older ones are dropped first.
const RAW_CDP_QUEUE_CAP: usize = 10_000;
/// Longest a raw CDP session poll waits for an event.
const RAW_CDP_POLL_MAX: Duration = Duration::from_secs(30);

fn raw_cdp_session_detached(method: Option<&str>) -> EngineError {
    let prefix = method.map(|m| format!("{m}: ")).unwrap_or_default();
    EngineError::coded(
        ErrorCode::InvalidRequest,
        format!("{prefix}CDP session is detached (its page was closed, or it was not attached to this page)"),
        false,
    )
}

struct RawCdpQueue {
    /// `(seq, { "seq", "method", "params" })`, oldest first.
    queue: VecDeque<(u64, Value)>,
    next_seq: u64,
}

/// A raw CDP session (`newCDPSession` or `newBrowserCDPSession`): its own per-session or
/// browser-level unbounded receiver, split from `queue` / `detached` so an active event-driven
/// `poll` never blocks concurrent `send` calls while waking in 0ms and batch-draining ready events.
struct RawCdpSession {
    rx: Mutex<mpsc::UnboundedReceiver<CdpEvent>>,
    state: Mutex<RawCdpQueue>,
    detached: AtomicBool,
}

impl RawCdpSession {
    fn new(rx: mpsc::UnboundedReceiver<CdpEvent>) -> Self {
        Self {
            rx: Mutex::new(rx),
            state: Mutex::new(RawCdpQueue {
                queue: VecDeque::new(),
                next_seq: 1,
            }),
            detached: AtomicBool::new(false),
        }
    }

    fn ingest_event(&self, state: &mut RawCdpQueue, session_id: Option<&str>, ev: CdpEvent) {
        match session_id {
            Some(id) => {
                if ev.session_id.as_deref() == Some(id) {
                    let seq = state.next_seq;
                    state.next_seq += 1;
                    if state.queue.len() >= RAW_CDP_QUEUE_CAP {
                        state.queue.pop_front();
                    }
                    state.queue.push_back((
                        seq,
                        json!({ "seq": seq, "method": ev.method, "params": ev.params }),
                    ));
                } else if ev.method == "Target.detachedFromTarget"
                    && ev.params["sessionId"].as_str() == Some(id)
                {
                    self.detached.store(true, Ordering::Release);
                }
            }
            None => {
                if ev.session_id.is_none() {
                    let seq = state.next_seq;
                    state.next_seq += 1;
                    if state.queue.len() >= RAW_CDP_QUEUE_CAP {
                        state.queue.pop_front();
                    }
                    state.queue.push_back((
                        seq,
                        json!({ "seq": seq, "method": ev.method, "params": ev.params }),
                    ));
                }
            }
        }
    }

    fn drain_ready_locked(
        &self,
        rx: &mut mpsc::UnboundedReceiver<CdpEvent>,
        state: &mut RawCdpQueue,
        session_id: Option<&str>,
    ) {
        loop {
            match rx.try_recv() {
                Ok(ev) => self.ingest_event(state, session_id, ev),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    self.detached.store(true, Ordering::Release);
                    break;
                }
            }
        }
    }

    async fn check_detached(&self, id: &str) -> bool {
        if let Ok(mut rx) = self.rx.try_lock() {
            let mut state = self.state.lock().await;
            self.drain_ready_locked(&mut rx, &mut state, Some(id));
        }
        self.detached.load(Ordering::Acquire)
    }

    async fn check_detached_browser(&self) -> bool {
        if let Ok(mut rx) = self.rx.try_lock() {
            let mut state = self.state.lock().await;
            self.drain_ready_locked(&mut rx, &mut state, None);
        }
        self.detached.load(Ordering::Acquire)
    }

    async fn poll(
        &self,
        session_id: Option<&str>,
        after_seq: u64,
        timeout_ms: u64,
    ) -> (Vec<Value>, bool) {
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(timeout_ms).min(RAW_CDP_POLL_MAX);
        let mut rx = self.rx.lock().await;
        loop {
            {
                let mut state = self.state.lock().await;
                self.drain_ready_locked(&mut rx, &mut state, session_id);
                while state.queue.front().is_some_and(|(seq, _)| *seq <= after_seq) {
                    state.queue.pop_front();
                }
                let is_detached = self.detached.load(Ordering::Acquire);
                if !state.queue.is_empty()
                    || is_detached
                    || timeout_ms == 0
                    || tokio::time::Instant::now() >= deadline
                {
                    let events = state.queue.iter().map(|(_, ev)| ev.clone()).collect();
                    return (events, is_detached);
                }
            }
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(ev)) => {
                    let mut state = self.state.lock().await;
                    self.ingest_event(&mut state, session_id, ev);
                    self.drain_ready_locked(&mut rx, &mut state, session_id);
                }
                Ok(None) => {
                    self.detached.store(true, Ordering::Release);
                }
                Err(_) => {
                    let mut state = self.state.lock().await;
                    self.drain_ready_locked(&mut rx, &mut state, session_id);
                    while state.queue.front().is_some_and(|(seq, _)| *seq <= after_seq) {
                        state.queue.pop_front();
                    }
                    let events = state.queue.iter().map(|(_, ev)| ev.clone()).collect();
                    return (events, self.detached.load(Ordering::Acquire));
                }
            }
        }
    }
}

/// CDP modifier bits: Alt 1, Control 2, Meta 4, Shift 8 (canonical names, see
/// `playright_engine::resolve_modifiers`).
fn modifier_bit(name: &str) -> u32 {
    match name {
        "Alt" => 1,
        "Control" => 2,
        "Meta" => 4,
        "Shift" => 8,
        _ => 0,
    }
}

/// Last pointer position and the buttons currently held (bit 1 left, 2 right, 4 middle).
#[derive(Default)]
struct MouseState {
    x: f64,
    y: f64,
    buttons: u8,
    /// Modifier keys held, by `keyboard.down()` or `set_modifiers` (CDP bits): the one source
    /// for keyboard and mouse events.
    modifiers: u32,
}

fn mouse_button_name(button: MouseButton) -> &'static str {
    match button {
        MouseButton::Left => "left",
        MouseButton::Right => "right",
        MouseButton::Middle => "middle",
    }
}

fn mouse_button_bit(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 1,
        MouseButton::Right => 2,
        MouseButton::Middle => 4,
    }
}

/// The `button` CDP reports on a move: the held button (left, then right, then middle).
fn held_button_name(buttons: u8) -> &'static str {
    if buttons & 1 != 0 {
        "left"
    } else if buttons & 2 != 0 {
        "right"
    } else if buttons & 4 != 0 {
        "middle"
    } else {
        "none"
    }
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
struct MediaEmulation {
    media: Option<String>,
    color_scheme: Option<String>,
    reduced_motion: Option<String>,
    forced_colors: Option<String>,
    contrast: Option<String>,
}

impl MediaEmulation {
    fn apply(
        &mut self,
        media: Option<&str>,
        color_scheme: Option<&str>,
        reduced_motion: Option<&str>,
        forced_colors: Option<&str>,
        contrast: Option<&str>,
    ) {
        let slots = [
            (&mut self.media, media),
            (&mut self.color_scheme, color_scheme),
            (&mut self.reduced_motion, reduced_motion),
            (&mut self.forced_colors, forced_colors),
            (&mut self.contrast, contrast),
        ];
        for (slot, incoming) in slots {
            match incoming {
                Some("null") => *slot = None,
                Some(v) => *slot = Some(v.to_string()),
                None => {}
            }
        }
    }

    fn is_active(&self) -> bool {
        self.media.is_some()
            || self.color_scheme.is_some()
            || self.reduced_motion.is_some()
            || self.forced_colors.is_some()
            || self.contrast.is_some()
    }

    fn cdp_params(&self) -> Value {
        let mut features = Vec::new();
        for (name, value) in [
            ("prefers-color-scheme", &self.color_scheme),
            ("prefers-reduced-motion", &self.reduced_motion),
            ("forced-colors", &self.forced_colors),
            ("prefers-contrast", &self.contrast),
        ] {
            if let Some(v) = value {
                features.push(json!({ "name": name, "value": v }));
            }
        }
        json!({ "media": self.media.clone().unwrap_or_default(), "features": features })
    }
}

/// Best-effort focus emulation + active lifecycle for a freshly attached page session, so
/// `requestAnimationFrame` keeps ticking when several targets share one headless browser.
/// Also enables `Target.setAutoAttach` for dedicated WebWorkers so `page.workers()` sees them.
async fn prime_target_activity(conn: &Arc<CdpConnection>, cdp_session_id: &str) {
    let short = Duration::from_millis(1500);
    let (_, _, worker_attach) = tokio::join!(
        conn.call_with_timeout(
            Some(cdp_session_id),
            "Emulation.setFocusEmulationEnabled",
            Some(json!({ "enabled": true })),
            short,
        ),
        conn.call_with_timeout(
            Some(cdp_session_id),
            "Page.setWebLifecycleState",
            Some(json!({ "state": "active" })),
            short,
        ),
        conn.call_with_timeout(
            Some(cdp_session_id),
            "Target.setAutoAttach",
            Some(json!({
                "autoAttach": true,
                "waitForDebuggerOnStart": true,
                "flatten": true,
                "filter": [
                    { "type": "worker", "exclude": false },
                    { "type": "iframe", "exclude": false },
                    { "exclude": true }
                ]
            })),
            short,
        ),
    );
    if worker_attach.is_err() {
        let _ = conn
            .call_with_timeout(
                Some(cdp_session_id),
                "Target.setAutoAttach",
                Some(json!({
                    "autoAttach": true,
                    "waitForDebuggerOnStart": false,
                    "flatten": true
                })),
                short,
            )
            .await;
    }
}

fn is_cdp_call_timeout(err: &EngineError) -> bool {
    matches!(err, EngineError::Internal(msg) if msg.starts_with("CDP call timed out"))
}

impl ChromiumPage {
    /// A raw session this page attached; any other id (the daemon's own session included) is
    /// refused.
    async fn raw_session(&self, id: &str) -> Result<Arc<RawCdpSession>, EngineError> {
        self.raw_sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| raw_cdp_session_detached(None))
    }

    async fn compute_css_selector_for_backend_node_in_session(
        &self,
        cdp_sid: &str,
        bnid: i64,
    ) -> Option<String> {
        let short = Duration::from_millis(500);
        let res = self
            .conn
            .call_with_timeout(
                Some(cdp_sid),
                "DOM.resolveNode",
                Some(json!({ "backendNodeId": bnid })),
                short,
            )
            .await
            .ok()?;
        let object_id = res["object"]["objectId"].as_str()?.to_string();
        let fn_src = r#"function() {
          if (!this || this.nodeType !== 1 || !this.isConnected) return null;
          if (this.id && document.querySelectorAll('#' + CSS.escape(this.id)).length === 1) {
            return '#' + CSS.escape(this.id);
          }
          const parts = [];
          let el = this;
          while (el && el.nodeType === 1 && el !== document.documentElement) {
            let seg = el.tagName.toLowerCase();
            if (el.id && document.querySelectorAll('#' + CSS.escape(el.id)).length === 1) {
              parts.unshift('#' + CSS.escape(el.id));
              break;
            }
            const parent = el.parentElement;
            if (parent) {
              let idx = 1;
              let sib = el.previousElementSibling;
              while (sib) {
                if (sib.tagName === el.tagName) idx++;
                sib = sib.previousElementSibling;
              }
              seg += ':nth-of-type(' + idx + ')';
            }
            parts.unshift(seg);
            el = parent;
          }
          const sel = parts.join(' > ');
          try {
            if (sel && document.querySelector(sel) === this) return sel;
          } catch {}
          return null;
        }"#;
        let call_res = self
            .conn
            .call_with_timeout(
                Some(cdp_sid),
                "Runtime.callFunctionOn",
                Some(json!({
                    "objectId": object_id,
                    "functionDeclaration": fn_src,
                    "returnByValue": true,
                })),
                short,
            )
            .await
            .ok();
        let _ = self
            .conn
            .call(
                Some(cdp_sid),
                "Runtime.releaseObject",
                Some(json!({ "objectId": object_id })),
            )
            .await;
        call_res
            .and_then(|v| v["result"]["value"].as_str().map(ToString::to_string))
            .filter(|s| !s.is_empty())
    }

    /// Time one CDP round-trip may take given the action deadline: never below 250ms (a call
    /// must be able to complete at all), never above 5s.
    fn call_budget(deadline: tokio::time::Instant) -> Duration {
        deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .clamp(Duration::from_millis(250), Duration::from_millis(5000))
    }

    /// Re-enables per-session focus emulation (best-effort) without calling `Page.bringToFront`,
    /// so parallel workers sharing one headless browser retain independent `document.hasFocus()`
    /// and `:focus-within` without stealing active focus from sibling tabs.
    async fn ensure_focus_emulation(&self) {
        let _ = self
            .conn
            .call_with_timeout(
                Some(&self.cdp_session_id),
                "Emulation.setFocusEmulationEnabled",
                Some(json!({ "enabled": true })),
                Duration::from_millis(500),
            )
            .await;
    }

    async fn eval_json_with_timeout(
        &self,
        script: &str,
        await_promise: bool,
        timeout_ms: u64,
    ) -> Result<Value, EngineError> {
        let rpc_timeout = Duration::from_millis(timeout_ms)
            .saturating_add(Duration::from_secs(5))
            .max(Duration::from_secs(30));
        let res = self
            .conn
            .call_with_timeout(
                Some(&self.cdp_session_id),
                "Runtime.evaluate",
                Some(json!({
                    "expression": script,
                    "awaitPromise": await_promise,
                    "returnByValue": true,
                })),
                rpc_timeout,
            )
            .await?;

        if let Some(exc) = res.get("exceptionDetails") {
            let msg = exc["exception"]["description"]
                .as_str()
                .or_else(|| exc["text"].as_str())
                .unwrap_or("JS evaluation error");
            return Err(EngineError::coded(
                ErrorCode::ScriptEvaluationError,
                msg.to_string(),
                false,
            ));
        }

        Ok(res["result"]["value"].clone())
    }

    fn is_nav_interrupted(err: &EngineError) -> bool {
        let msg = err.to_string();
        msg.contains("Execution context was destroyed")
            || msg.contains("Cannot find context")
            || msg.contains("Inspected target navigated or closed")
    }

    async fn eval_with_nav_retry(
        &self,
        timeout_ms: u64,
        build_js: impl Fn(u64) -> String,
    ) -> Result<Value, EngineError> {
        let start = tokio::time::Instant::now();
        let deadline = start + Duration::from_millis(timeout_ms);
        let zero_retry_deadline = start + Duration::from_millis(150);
        let mut zero_retried = false;
        loop {
            let remaining_ms = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .as_millis() as u64;
            let script_budget = if timeout_ms == 0 { 0 } else { remaining_ms.max(50) };
            let script = build_js(script_budget);
            match self.eval_json_with_timeout(&script, true, script_budget).await {
                Ok(v) => return Ok(v),
                Err(err) if Self::is_nav_interrupted(&err) => {
                    let now = tokio::time::Instant::now();
                    if now < deadline || (timeout_ms == 0 && !zero_retried && now < zero_retry_deadline) {
                        if timeout_ms == 0 {
                            zero_retried = true;
                        }
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        continue;
                    }
                    return Err(err);
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Event-driven wait for main-frame `document.readyState` to reach `"interactive"` or
    /// `"complete"`. Subscribes to the session event stream *before* the initial `readyState`
    /// probe so `Page.domContentEventFired` / `Page.loadEventFired` / `Page.frameStoppedLoading`
    /// firing right after the probe can never be missed.
    async fn wait_load_event(&self, timeout_ms: u64) -> Result<(), EngineError> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let mut rx = self.conn.subscribe_session(&self.cdp_session_id);

        let probe_ready = || async {
            let rem_ms = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .as_millis() as u64;
            let budget_ms = rem_ms.clamp(100, 5_000);
            match self
                .eval_json_with_timeout("document.readyState", false, budget_ms)
                .await
            {
                Ok(state) => Ok(matches!(
                    state.as_str(),
                    Some("interactive") | Some("complete")
                )),
                Err(err) if Self::is_nav_interrupted(&err) => Ok(false),
                Err(err) => Err(err),
            }
        };

        if probe_ready().await? {
            return Ok(());
        }

        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(EngineError::coded(
                    ErrorCode::NavigationTimeout,
                    "timed out waiting for document.readyState",
                    true,
                ));
            }
            let step = (deadline - now).min(Duration::from_millis(250));
            let mut should_probe = false;
            match tokio::time::timeout(step, rx.recv()).await {
                Ok(Some(ev)) => {
                    match ev.method.as_str() {
                        "Page.domContentEventFired" | "Page.loadEventFired" => {
                            should_probe = true;
                        }
                        "Page.frameStoppedLoading"
                            if ev.params["frameId"].as_str() == Some(&self.target_id) =>
                        {
                            should_probe = true;
                        }
                        "Page.lifecycleEvent"
                            if ev.params["frameId"].as_str() == Some(&self.target_id)
                                && matches!(
                                    ev.params["name"].as_str(),
                                    Some("DOMContentLoaded" | "load")
                                ) =>
                        {
                            should_probe = true;
                        }
                        "Target.detachedFromTarget"
                            if ev.params["sessionId"].as_str() == Some(&self.cdp_session_id) =>
                        {
                            return Err(EngineError::Disconnected(
                                "target detached while waiting for document load".to_string(),
                            ));
                        }
                        "Inspector.detached" | "Inspector.targetCrashed" => {
                            return Err(EngineError::Disconnected(
                                "target crashed or detached while waiting for document load"
                                    .to_string(),
                            ));
                        }
                        _ => {}
                    }
                    // Drain any coalesced lifecycle events that arrived in the same burst.
                    while let Ok(more) = rx.try_recv() {
                        if matches!(
                            more.method.as_str(),
                            "Page.domContentEventFired"
                                | "Page.loadEventFired"
                                | "Page.frameStoppedLoading"
                        ) {
                            should_probe = true;
                        }
                    }
                }
                Ok(None) => {
                    return Err(EngineError::Disconnected(
                        "CDP session closed while waiting for document load".to_string(),
                    ));
                }
                Err(_) => {
                    // Fallback check if an unconventional transition reached ready without lifecycle events.
                    should_probe = true;
                }
            }

            if should_probe && probe_ready().await? {
                return Ok(());
            }
        }
    }

    async fn release_object(&self, obj_id: &str) {
        let _ = self
            .conn
            .call(
                Some(&self.cdp_session_id),
                "Runtime.releaseObject",
                Some(json!({ "objectId": obj_id })),
            )
            .await;
    }

    /// After a history move or a reload: waits for the new document (then for it to be
    /// interactive). `raw_rx` was subscribed before the move. Gives up looking for a commit after
    /// 2 s unless the main frame is loading a document meanwhile: a slow server then gets the
    /// whole timeout, and the old document is never taken for the new one.
    async fn wait_nav_transition(
        &self,
        prev_url: Option<&str>,
        mut ev_rx: broadcast::Receiver<EngineRawEvent>,
        mut raw_rx: mpsc::UnboundedReceiver<CdpEvent>,
        timeout_ms: u64,
    ) -> Result<(), EngineError> {
        let start = tokio::time::Instant::now();
        let commit_deadline = start + Duration::from_millis(timeout_ms.min(2000));
        let deadline = start + Duration::from_millis(timeout_ms);
        let mut nav = MainFrameNavigation {
            session: &self.cdp_session_id,
            main: &self.target_id,
            started: false,
            document: None,
        };
        let mut pending_raw: Option<CdpEvent> = None;
        loop {
            if let Some(ev) = pending_raw.take() {
                match nav.signal(&ev) {
                    Some(NavigationSignal::Committed(_)) => {
                        let elapsed = start.elapsed().as_millis() as u64;
                        let rem = timeout_ms.saturating_sub(elapsed).max(200);
                        return self.wait_load_event(rem).await;
                    }
                    Some(NavigationSignal::Ended) => return Ok(()),
                    _ => {}
                }
            }
            while let Ok(ev) = raw_rx.try_recv() {
                match nav.signal(&ev) {
                    Some(NavigationSignal::Committed(_)) => {
                        let elapsed = start.elapsed().as_millis() as u64;
                        let rem = timeout_ms.saturating_sub(elapsed).max(200);
                        return self.wait_load_event(rem).await;
                    }
                    // No new document after all (a 204, a cancelled load): the page stays.
                    Some(NavigationSignal::Ended) => return Ok(()),
                    _ => {}
                }
            }
            while let Ok(ev) = ev_rx.try_recv() {
                if matches!(ev, EngineRawEvent::FrameNavigated { .. }) {
                    let elapsed = start.elapsed().as_millis() as u64;
                    let rem = timeout_ms.saturating_sub(elapsed).max(200);
                    return self.wait_load_event(rem).await;
                }
            }
            if let Ok(marker_alive) = self.eval_json("window.__pr_nav_marker === true", false).await {
                if marker_alive.as_bool() != Some(true) {
                    let elapsed = start.elapsed().as_millis() as u64;
                    let rem = timeout_ms.saturating_sub(elapsed).max(200);
                    return self.wait_load_event(rem).await;
                }
            }
            if let Some(prev) = prev_url {
                if let Ok(now) = self.current_url().await {
                    if now != prev {
                        let elapsed = start.elapsed().as_millis() as u64;
                        let rem = timeout_ms.saturating_sub(elapsed).max(200);
                        return self.wait_load_event(rem).await;
                    }
                }
            }
            let now = tokio::time::Instant::now();
            let loading = nav.started || nav.document.is_some();
            if now >= commit_deadline && !loading {
                break;
            }
            if now >= deadline {
                return Err(EngineError::coded(
                    ErrorCode::NavigationTimeout,
                    format!("the new document did not arrive within {timeout_ms}ms"),
                    true,
                ));
            }
            let wait_cap = if loading { deadline } else { commit_deadline };
            let step = wait_cap
                .saturating_duration_since(now)
                .min(Duration::from_millis(50));
            tokio::select! {
                maybe_raw = raw_rx.recv() => {
                    if let Some(ev) = maybe_raw {
                        pending_raw = Some(ev);
                    } else {
                        break;
                    }
                }
                maybe_ev = ev_rx.recv() => {
                    if matches!(maybe_ev, Ok(EngineRawEvent::FrameNavigated { .. })) {
                        let elapsed = start.elapsed().as_millis() as u64;
                        let rem = timeout_ms.saturating_sub(elapsed).max(200);
                        return self.wait_load_event(rem).await;
                    }
                }
                _ = tokio::time::sleep(step) => {}
            }
        }
        let elapsed = start.elapsed().as_millis() as u64;
        let rem = timeout_ms.saturating_sub(elapsed).max(200);
        self.wait_load_event(rem).await
    }

    async fn resolve_node_object_id(
        &self,
        backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
        role_name: Option<(&str, &str)>,
        text_query: Option<&str>,
    ) -> Result<Option<(String, Option<i64>)>, EngineError> {
        self.resolve_node_object_id_within(
            backend_node_id,
            fallback_css,
            role_name,
            text_query,
            tokio::time::Instant::now() + Duration::from_secs(30),
        )
        .await
    }

    async fn resolve_node_object_id_within(
        &self,
        backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
        role_name: Option<(&str, &str)>,
        text_query: Option<&str>,
        deadline: tokio::time::Instant,
    ) -> Result<Option<(String, Option<i64>)>, EngineError> {
        // Budget is recomputed before every round-trip so the calls share one deadline
        // instead of each getting the full remaining time.
        let budget = || Self::call_budget(deadline);
        // Tier 1: exact backendNodeId resolution
        if let Some(bnid) = backend_node_id {
            if let Ok(res) = self
                .conn
                .call_with_timeout(
                    Some(&self.cdp_session_id),
                    "DOM.resolveNode",
                    Some(json!({ "backendNodeId": bnid })),
                    budget(),
                )
                .await
            {
                if let Some(obj_id) = res["object"]["objectId"].as_str() {
                    // Verify node is still attached in document
                    let connected = self
                        .conn
                        .call_with_timeout(
                            Some(&self.cdp_session_id),
                            "Runtime.callFunctionOn",
                            Some(json!({
                                "objectId": obj_id,
                                "functionDeclaration": "function() { return !!this.isConnected; }",
                                "returnByValue": true,
                            })),
                            budget(),
                        )
                        .await;
                    if connected
                        .ok()
                        .and_then(|v| v["result"]["value"].as_bool())
                        .unwrap_or(false)
                    {
                        return Ok(Some((obj_id.to_string(), Some(bnid))));
                    }
                    self.release_object(obj_id).await;
                }
            }
        }

        // Tier 2 & 3: role+name -> fallback_css -> text query (or resolved iframe locator handle)
        let expr = if fallback_css.is_none() && role_name.is_none() && text_query.is_none() {
            "(window.__prAmbiguousTarget = 0, window.__pr_loc_target || null)".to_string()
        } else if backend_node_id.is_some() {
            // The ref's own DOM node is gone (the document was rebuilt or the node was replaced):
            // refuse positional CSS fallbacks and apply bound identity recovery.
            let Some(rebound_role) = playright_engine::dom_js::rebound_role_for_lost_node(
                role_name,
                fallback_css,
                text_query,
            ) else {
                return Ok(None);
            };
            let role_pair = rebound_role.as_ref().map(|(r, n)| (r.as_str(), n.as_str()));
            build_resolve_selector_js(fallback_css, role_pair, text_query)
        } else {
            build_resolve_selector_js(fallback_css, role_name, text_query)
        };
        let eval_res = self
            .conn
            .call_with_timeout(
                Some(&self.cdp_session_id),
                "Runtime.evaluate",
                Some(json!({
                    "expression": expr,
                    "returnByValue": false,
                })),
                budget(),
            )
            .await?;

        if eval_res["result"]["subtype"].as_str() == Some("null")
            || eval_res["result"]["type"].as_str() == Some("undefined")
        {
            return Ok(None);
        }

        let Some(obj_id) = eval_res["result"]["objectId"].as_str() else {
            return Ok(None);
        };

        let described_bnid = self
            .conn
            .call_with_timeout(
                Some(&self.cdp_session_id),
                "DOM.describeNode",
                Some(json!({ "objectId": obj_id })),
                budget(),
            )
            .await
            .ok()
            .and_then(|v| v["node"]["backendNodeId"].as_i64());

        Ok(Some((obj_id.to_string(), described_bnid)))
    }
}

#[async_trait]
impl EnginePage for ChromiumPage {
    fn page_id(&self) -> &str {
        &self.target_id
    }

    async fn navigate(&self, url: &str, timeout_ms: u64) -> Result<NavigationOutcome, EngineError> {
        self.release_all_handles().await;
        let rpc_timeout = Duration::from_millis(timeout_ms)
            .saturating_add(Duration::from_secs(5))
            .max(Duration::from_secs(30));
        let res = tokio::time::timeout(
            Duration::from_millis(timeout_ms),
            self.conn.call_with_timeout(
                Some(&self.cdp_session_id),
                "Page.navigate",
                Some(json!({ "url": url })),
                rpc_timeout,
            ),
        )
        .await
        .map_err(|_| {
            EngineError::coded(
                ErrorCode::NavigationTimeout,
                format!("navigation to {url} timed out after {timeout_ms}ms"),
                true,
            )
        })??;

        if let Some(err_text) = res["errorText"].as_str() {
            return Err(EngineError::coded(
                ErrorCode::NavigationFailed,
                format!("failed to navigate to {url}: {err_text}"),
                true,
            ));
        }

        self.wait_load_event(timeout_ms).await?;
        let final_url = self.current_url().await.unwrap_or_else(|_| url.to_string());
        let title = self.current_title().await.unwrap_or_default();
        Ok(NavigationOutcome { final_url, title })
    }

    async fn set_content(
        &self,
        html: &str,
        wait_until: &str,
        timeout_ms: u64,
    ) -> Result<(), EngineError> {
        if !self.javascript_enabled {
            let script = playright_engine::dom_js::build_set_content_js(html, "commit", 0);
            let effective_timeout = if timeout_ms == 0 { 300_000 } else { timeout_ms };
            let deadline = tokio::time::Instant::now() + Duration::from_millis(effective_timeout);
            self.eval_json_with_timeout(&script, true, effective_timeout)
                .await?;
            if wait_until != "commit" {
                loop {
                    if let Ok(rs) = self.eval_json("document.readyState", false).await {
                        let state = rs.as_str().unwrap_or("");
                        let ready = if wait_until == "domcontentloaded" {
                            state == "interactive" || state == "complete"
                        } else {
                            state == "complete"
                        };
                        if ready {
                            break;
                        }
                    }
                    if tokio::time::Instant::now() >= deadline {
                        return Err(EngineError::coded(
                            ErrorCode::NavigationTimeout,
                            format!("page.setContent timed out after {timeout_ms}ms"),
                            true,
                        ));
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
            return Ok(());
        }
        let script = playright_engine::dom_js::build_set_content_js(html, wait_until, timeout_ms);
        let effective_timeout = if timeout_ms == 0 { 300_000 } else { timeout_ms };
        let outer_timeout = Duration::from_millis(effective_timeout.saturating_add(500));
        let res = tokio::time::timeout(
            outer_timeout,
            self.eval_json_with_timeout(&script, true, effective_timeout),
        )
        .await;
        match res {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(err)) => {
                if err
                    .to_string()
                    .contains(playright_engine::dom_js::SET_CONTENT_TIMEOUT_MARKER)
                {
                    Err(EngineError::coded(
                        ErrorCode::NavigationTimeout,
                        format!("page.setContent timed out after {timeout_ms}ms"),
                        true,
                    ))
                } else {
                    Err(err)
                }
            }
            Err(_) => Err(EngineError::coded(
                ErrorCode::NavigationTimeout,
                format!("page.setContent timed out after {timeout_ms}ms"),
                true,
            )),
        }
    }

    async fn go_back(&self, timeout_ms: u64) -> Result<(), EngineError> {
        let hist = self
            .conn
            .call(Some(&self.cdp_session_id), "Page.getNavigationHistory", None)
            .await?;
        let idx = hist["currentIndex"].as_u64().unwrap_or(0) as usize;
        if idx == 0 {
            return Ok(());
        }
        let prev_url = self.current_url().await.ok();
        let _ = self.eval_json("window.__pr_nav_marker = true", false).await;
        let ev_rx = self.telemetry.lock().await.events_tx.subscribe();
        let raw_rx = self.conn.subscribe_session(&self.cdp_session_id);
        self.eval_json("history.back()", false).await?;
        self.release_all_handles().await;
        self.wait_nav_transition(prev_url.as_deref(), ev_rx, raw_rx, timeout_ms)
            .await
    }

    async fn go_forward(&self, timeout_ms: u64) -> Result<(), EngineError> {
        let hist = self
            .conn
            .call(Some(&self.cdp_session_id), "Page.getNavigationHistory", None)
            .await?;
        let idx = hist["currentIndex"].as_u64().unwrap_or(0) as usize;
        let count = hist["entries"].as_array().map(|a| a.len()).unwrap_or(0);
        if idx + 1 >= count {
            return Ok(());
        }
        let prev_url = self.current_url().await.ok();
        let _ = self.eval_json("window.__pr_nav_marker = true", false).await;
        let ev_rx = self.telemetry.lock().await.events_tx.subscribe();
        let raw_rx = self.conn.subscribe_session(&self.cdp_session_id);
        self.eval_json("history.forward()", false).await?;
        self.release_all_handles().await;
        self.wait_nav_transition(prev_url.as_deref(), ev_rx, raw_rx, timeout_ms)
            .await
    }

    async fn reload(&self, timeout_ms: u64) -> Result<(), EngineError> {
        self.release_all_handles().await;
        let _ = self.eval_json("window.__pr_nav_marker = true", false).await;
        let ev_rx = self.telemetry.lock().await.events_tx.subscribe();
        let raw_rx = self.conn.subscribe_session(&self.cdp_session_id);
        let rpc_timeout = Duration::from_millis(timeout_ms)
            .saturating_add(Duration::from_secs(5))
            .max(Duration::from_secs(30));
        tokio::time::timeout(
            Duration::from_millis(timeout_ms),
            self.conn.call_with_timeout(
                Some(&self.cdp_session_id),
                "Page.reload",
                None,
                rpc_timeout,
            ),
        )
        .await
        .map_err(|_| {
            EngineError::coded(
                ErrorCode::NavigationTimeout,
                format!("reload timed out after {timeout_ms}ms"),
                true,
            )
        })??;
        self.wait_nav_transition(None, ev_rx, raw_rx, timeout_ms).await
    }

    async fn add_page_init_script(&self, script: &str) -> Result<(), EngineError> {
        let oopif_sids = {
            let mut guard = self.telemetry.lock().await;
            guard.page_init_scripts.push(script.to_string());
            guard.oopif_sessions.keys().cloned().collect::<Vec<_>>()
        };
        self.conn
            .call(
                Some(&self.cdp_session_id),
                "Page.addScriptToEvaluateOnNewDocument",
                Some(json!({ "source": script })),
            )
            .await?;
        for osid in oopif_sids {
            let _ = self
                .conn
                .call(
                    Some(&osid),
                    "Page.addScriptToEvaluateOnNewDocument",
                    Some(json!({ "source": script })),
                )
                .await;
        }
        Ok(())
    }

    async fn set_viewport(&self, viewport: ViewportConfig) -> Result<(), EngineError> {
        *self.viewport.lock().await = viewport.clone();
        self.conn
            .call(
                Some(&self.cdp_session_id),
                "Emulation.setDeviceMetricsOverride",
                Some(json!({
                    "width": viewport.width,
                    "height": viewport.height,
                    "deviceScaleFactor": viewport.device_scale_factor,
                    "mobile": self.is_mobile,
                })),
            )
            .await?;
        Ok(())
    }

    async fn set_lifecycle_state(&self, state: LifecycleState) -> Result<(), EngineError> {
        let s = match state {
            LifecycleState::Active => "active",
            LifecycleState::Frozen => "frozen",
        };
        let _ = self
            .conn
            .call(
                Some(&self.cdp_session_id),
                "Page.setWebLifecycleState",
                Some(json!({ "state": s })),
            )
            .await;
        if state == LifecycleState::Active {
            self.ensure_focus_emulation().await;
        }
        Ok(())
    }

    async fn current_url(&self) -> Result<String, EngineError> {
        let v = self.eval_json("window.location.href", false).await?;
        Ok(v.as_str().unwrap_or("about:blank").to_string())
    }

    async fn current_title(&self) -> Result<String, EngineError> {
        let v = self.eval_json("document.title", false).await?;
        Ok(v.as_str().unwrap_or_default().to_string())
    }

    async fn eval_json(&self, script: &str, await_promise: bool) -> Result<Value, EngineError> {
        self.eval_json_with_timeout(script, await_promise, 25_000).await
    }

    async fn extract_interactive(
        &self,
        full_page: bool,
        max_badges: usize,
    ) -> Result<Vec<InteractiveElementRaw>, EngineError> {
        let expr = build_extract_interactive_js(full_page, max_badges);
        let val = self.eval_json(&expr, false).await?;
        let mut elements: Vec<InteractiveElementRaw> = serde_json::from_value(val)
            .map_err(|e| EngineError::Internal(format!("failed to decode interactive refs: {e}")))?;

        // Bind backendNodeId for extracted elements stored in window.__pr_last_nodes,
        // pipelining `DOM.describeNode` calls in one burst and releasing temporary handles via
        // a single `Runtime.releaseObjectGroup` call.
        if let Ok(nodes_arr) = self
            .conn
            .call(
                Some(&self.cdp_session_id),
                "Runtime.evaluate",
                Some(json!({
                    "expression": "window.__pr_last_nodes || []",
                    "objectGroup": PLAYRIGHT_INTERACTIVE_OBJECT_GROUP,
                    "returnByValue": false,
                })),
            )
            .await
        {
            if let Some(arr_obj_id) = nodes_arr["result"]["objectId"].as_str() {
                if let Ok(props) = self
                    .conn
                    .call(
                        Some(&self.cdp_session_id),
                        "Runtime.getProperties",
                        Some(json!({
                            "objectId": arr_obj_id,
                            "ownProperties": true,
                        })),
                    )
                    .await
                {
                    if let Some(prop_list) = props["result"].as_array() {
                        let mut targets: Vec<(usize, String)> = Vec::new();
                        for prop in prop_list {
                            let Some(idx) = prop["name"]
                                .as_str()
                                .and_then(|s| s.parse::<usize>().ok())
                                .filter(|&idx| idx < elements.len())
                            else {
                                continue;
                            };
                            if let Some(el_obj_id) = prop["value"]["objectId"].as_str() {
                                targets.push((idx, el_obj_id.to_string()));
                            }
                        }
                        if !targets.is_empty() {
                            let describe_futs = targets.iter().map(|(idx, el_obj_id)| {
                                let idx = *idx;
                                let oid = el_obj_id.clone();
                                async move {
                                    let bnid = self
                                        .conn
                                        .call(
                                            Some(&self.cdp_session_id),
                                            "DOM.describeNode",
                                            Some(json!({ "objectId": oid })),
                                        )
                                        .await
                                        .ok()
                                        .and_then(|desc| desc["node"]["backendNodeId"].as_i64());
                                    (idx, bnid)
                                }
                            });
                            for (idx, bnid) in join_all_futs(describe_futs).await {
                                elements[idx].backend_node_id = bnid;
                            }
                        }
                    }
                }
                let _ = self
                    .conn
                    .call(
                        Some(&self.cdp_session_id),
                        "Runtime.releaseObjectGroup",
                        Some(json!({ "objectGroup": PLAYRIGHT_INTERACTIVE_OBJECT_GROUP })),
                    )
                    .await;
            }
        }

        Ok(elements)
    }

    async fn check_actionability(
        &self,
        backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
        role_name: Option<(&str, &str)>,
        text_query: Option<&str>,
        force: bool,
        timeout_ms: u64,
    ) -> Result<ActionPointResult, EngineError> {
        let started = tokio::time::Instant::now();
        let deadline = started + Duration::from_millis(timeout_ms);
        // Ambient motion (bobbing CTAs, pulsing pills) never satisfies the 2-frame stability
        // check; after this grace period one hit-test-only probe is allowed instead.
        let unstable_grace = Duration::from_millis((timeout_ms / 2).min(750));
        let mut unstable_since: Option<tokio::time::Instant> = None;
        let mut last_result = ActionPointResult::NotFound;

        loop {
            // Every CDP round-trip is bounded by what is left of the caller's budget, so a hung
            // page function can never outlive `--timeout` (previously a fixed 30s transport cap).
            let lenient = !force
                && unstable_since.is_some_and(|since| since.elapsed() >= unstable_grace);

            let resolved = match self
                .resolve_node_object_id_within(
                    backend_node_id,
                    fallback_css,
                    role_name,
                    text_query,
                    deadline,
                )
                .await
            {
                Ok(r) => r,
                Err(err) if is_cdp_call_timeout(&err) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Ok(last_result);
                    }
                    continue;
                }
                Err(err) => return Err(err),
            };
            if let Some((obj_id, resolved_bnid)) = resolved {
                let res = self
                    .conn
                    .call_with_timeout(
                        Some(&self.cdp_session_id),
                        "Runtime.callFunctionOn",
                        Some(json!({
                            "objectId": obj_id,
                            "functionDeclaration": CHECK_ACTIONABILITY_FN_JS,
                            "arguments": [{ "value": force }, { "value": lenient }, { "value": !self.javascript_enabled }],
                            "awaitPromise": true,
                            "returnByValue": true,
                        })),
                        Self::call_budget(deadline),
                    )
                    .await;
                self.release_object(&obj_id).await;
                match res {
                    Ok(res) => {
                        if let Ok(mut parsed) = serde_json::from_value::<ActionPointResult>(
                            res["result"]["value"].clone(),
                        ) {
                            if let ActionPointResult::Ready {
                                backend_node_id: ref mut bn,
                                ..
                            } = parsed
                            {
                                *bn = resolved_bnid.or(backend_node_id);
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
                    // The element exists but its page-side probe never returned in time:
                    // report it as not stable rather than a raw transport timeout.
                    Err(err) if is_cdp_call_timeout(&err) => {
                        last_result = ActionPointResult::NotStable;
                    }
                    Err(err) => return Err(err),
                }
            } else {
                unstable_since = None;
                // The resolver leaves a count behind when it refused to guess between several
                // controls: that is "ambiguous", which retrying will not fix.
                let ambiguous = self
                    .eval_json_with_timeout(
                        "window.__prAmbiguousTarget | 0",
                        false,
                        Self::call_budget(deadline).as_millis() as u64,
                    )
                    .await
                    .ok()
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                if ambiguous > 0 {
                    return Ok(ActionPointResult::Ambiguous { count: ambiguous as u32 });
                }
                last_result = ActionPointResult::NotFound;
            }

            if tokio::time::Instant::now() >= deadline {
                return Ok(last_result);
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    async fn mouse_move(&self, x: f64, y: f64) -> Result<(), EngineError> {
        // A move while a button is held is a drag: CDP needs `button` and `buttons` for the page
        // to see `mousemove` with the right `buttons`.
        let (buttons, modifiers) = {
            let mut m = self.mouse.lock().unwrap();
            m.x = x;
            m.y = y;
            (m.buttons, m.modifiers)
        };
        self.conn
            .call(
                Some(&self.cdp_session_id),
                "Input.dispatchMouseEvent",
                Some(json!({
                    "type": "mouseMoved",
                    "x": x,
                    "y": y,
                    "button": held_button_name(buttons),
                    "buttons": buttons,
                    "modifiers": modifiers,
                })),
            )
            .await?;
        Ok(())
    }

    async fn held_modifiers(&self) -> Vec<String> {
        let bits = self.mouse.lock().unwrap().modifiers;
        [(1, "Alt"), (2, "Control"), (4, "Meta"), (8, "Shift")]
            .into_iter()
            .filter(|(b, _)| bits & b != 0)
            .map(|(_, n)| n.to_string())
            .collect()
    }

    async fn set_modifiers(&self, modifiers: &[String]) -> Result<(), EngineError> {
        // Playwright walks its modifier list in this fixed order to press and to release
        // (`ensureModifiers`): (bit, key, code, virtual key code).
        const KEYS: [(u32, &str, &str, u32); 4] = [
            (1, "Alt", "AltLeft", 18),
            (2, "Control", "ControlLeft", 17),
            (4, "Meta", "MetaLeft", 91),
            (8, "Shift", "ShiftLeft", 16),
        ];
        let held = playright_engine::resolve_modifiers(modifiers)?;
        let target = held.iter().fold(0u32, |acc, m| acc | modifier_bit(m));
        for (bit, key, code, vk) in KEYS {
            let (want, now_held) = (target & bit != 0, self.mouse.lock().unwrap().modifiers & bit != 0);
            if want == now_held {
                continue;
            }
            let after = {
                let m = self.mouse.lock().unwrap();
                if want { m.modifiers | bit } else { m.modifiers & !bit }
            };
            self.conn
                .call(
                    Some(&self.cdp_session_id),
                    "Input.dispatchKeyEvent",
                    Some(json!({
                        "type": if want { "rawKeyDown" } else { "keyUp" },
                        "modifiers": after, "key": key, "code": code,
                        "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": vk, "location": 1,
                    })),
                )
                .await?;
            // Recorded only once the browser took the event.
            // Only this key's bit: a `keyboard.down()` that ran during the await stays held.
            {
                let mut m = self.mouse.lock().unwrap();
                m.modifiers = (m.modifiers & !bit) | (after & bit);
            }
        }
        Ok(())
    }

    async fn cancel_download(&self, download_id: &str) -> Result<(), EngineError> {
        self.conn
            .call(
                None,
                "Browser.cancelDownload",
                Some(json!({ "guid": download_id, "browserContextId": self.browser_context_id })),
            )
            .await?;
        Ok(())
    }

    async fn mouse_move_steps(&self, x: f64, y: f64, steps: u32) -> Result<(), EngineError> {
        let (from_x, from_y) = {
            let m = self.mouse.lock().unwrap();
            (m.x, m.y)
        };
        let steps = steps.max(1);
        for i in 1..=steps {
            let frac = f64::from(i) / f64::from(steps);
            self.mouse_move(from_x + (x - from_x) * frac, from_y + (y - from_y) * frac)
                .await?;
        }
        Ok(())
    }

    async fn mouse_down(&self, button: MouseButton, click_count: u8) -> Result<(), EngineError> {
        let (x, y, buttons, modifiers) = {
            let m = self.mouse.lock().unwrap();
            (m.x, m.y, m.buttons | mouse_button_bit(button), m.modifiers)
        };
        self.conn
            .call(
                Some(&self.cdp_session_id),
                "Input.dispatchMouseEvent",
                Some(json!({
                    "type": "mousePressed",
                    "x": x,
                    "y": y,
                    "button": mouse_button_name(button),
                    "buttons": buttons,
                    "modifiers": modifiers,
                    "clickCount": click_count,
                })),
            )
            .await?;
        self.mouse.lock().unwrap().buttons = buttons;
        Ok(())
    }

    async fn mouse_up(&self, button: MouseButton, click_count: u8) -> Result<(), EngineError> {
        let (x, y, buttons, modifiers) = {
            let m = self.mouse.lock().unwrap();
            (m.x, m.y, m.buttons & !mouse_button_bit(button), m.modifiers)
        };
        self.conn
            .call(
                Some(&self.cdp_session_id),
                "Input.dispatchMouseEvent",
                Some(json!({
                    "type": "mouseReleased",
                    "x": x,
                    "y": y,
                    "button": mouse_button_name(button),
                    "buttons": buttons,
                    "modifiers": modifiers,
                    "clickCount": click_count,
                })),
            )
            .await?;
        self.mouse.lock().unwrap().buttons = buttons;
        Ok(())
    }

    async fn mouse_wheel(&self, delta_x: f64, delta_y: f64) -> Result<(), EngineError> {
        let (x, y, buttons, modifiers) = {
            let m = self.mouse.lock().unwrap();
            (m.x, m.y, m.buttons, m.modifiers)
        };
        self.conn
            .call(
                Some(&self.cdp_session_id),
                "Input.dispatchMouseEvent",
                Some(json!({
                    "type": "mouseWheel",
                    "x": x,
                    "y": y,
                    "deltaX": delta_x,
                    "deltaY": delta_y,
                    "buttons": buttons,
                    "modifiers": modifiers,
                    "pointerType": "mouse",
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
        let btn = match button {
            MouseButton::Left => "left",
            MouseButton::Right => "right",
            MouseButton::Middle => "middle",
        };
        self.mouse_move(x, y).await?;
        let modifiers = self.mouse.lock().unwrap().modifiers;
        for count in 1..=click_count {
            self.conn
                .call(
                    Some(&self.cdp_session_id),
                    "Input.dispatchMouseEvent",
                    Some(json!({
                        "type": "mousePressed",
                        "x": x,
                        "y": y,
                        "button": btn,
                        "modifiers": modifiers,
                        "clickCount": count,
                    })),
                )
                .await?;
            self.conn
                .call(
                    Some(&self.cdp_session_id),
                    "Input.dispatchMouseEvent",
                    Some(json!({
                        "type": "mouseReleased",
                        "x": x,
                        "y": y,
                        "button": btn,
                        "modifiers": modifiers,
                        "clickCount": count,
                    })),
                )
                .await?;
        }
        Ok(())
    }

    async fn touchscreen_tap(&self, x: f64, y: f64) -> Result<(), EngineError> {
        let modifiers = self.mouse.lock().unwrap().modifiers;
        self.conn
            .call(
                Some(&self.cdp_session_id),
                "Input.dispatchTouchEvent",
                Some(json!({
                    "type": "touchStart",
                    "modifiers": modifiers,
                    "touchPoints": [{ "x": x.round(), "y": y.round() }],
                })),
            )
            .await?;
        self.conn
            .call(
                Some(&self.cdp_session_id),
                "Input.dispatchTouchEvent",
                Some(json!({
                    "type": "touchEnd",
                    "modifiers": modifiers,
                    "touchPoints": [],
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
        self.mouse_click(x, y, MouseButton::Left, 1).await?;

        if let Some((obj_id, _)) = self
            .resolve_node_object_id(backend_node_id, fallback_css, None, None)
            .await?
        {
            if clear {
                let _ = self
                    .conn
                    .call(
                        Some(&self.cdp_session_id),
                        "Runtime.callFunctionOn",
                        Some(json!({
                            "objectId": obj_id,
                            "functionDeclaration": r#"function() {
                              this.focus();
                              if (typeof this.select === 'function') this.select();
                              else if (this.isContentEditable) {
                                const doc = this.ownerDocument || document;
                                const win = doc.defaultView || window;
                                const r = doc.createRange();
                                r.selectNodeContents(this);
                                const s = win.getSelection();
                                if (s) {
                                  s.removeAllRanges();
                                  s.addRange(r);
                                }
                              }
                            }"#,
                        })),
                    )
                    .await;
                if value.is_empty() {
                    self.key_press("Backspace").await?;
                }
            }
            self.release_object(&obj_id).await;
        }

        if !value.is_empty() {
            self.conn
                .call(
                    Some(&self.cdp_session_id),
                    "Input.insertText",
                    Some(json!({ "text": value })),
                )
                .await?;
        }

        // Verify value settled on input/textarea (fallback to native descriptor for special inputs)
        if let Some((obj_id, _)) = self
            .resolve_node_object_id(backend_node_id, fallback_css, None, None)
            .await?
        {
            let _ = self
                .conn
                .call(
                    Some(&self.cdp_session_id),
                    "Runtime.callFunctionOn",
                    Some(json!({
                        "objectId": obj_id,
                        "functionDeclaration": r#"function(expected) {
                          const win = this.ownerDocument?.defaultView || window;
                          if ('value' in this && this.value !== expected && !this.isContentEditable) {
                            const proto = this.tagName === 'TEXTAREA'
                              ? win.HTMLTextAreaElement.prototype
                              : win.HTMLInputElement.prototype;
                            const desc = Object.getOwnPropertyDescriptor(proto, 'value');
                            if (desc && desc.set) desc.set.call(this, expected);
                            else this.value = expected;
                            this.dispatchEvent(new win.Event('input', { bubbles: true }));
                          }
                          this.dispatchEvent(new win.Event('change', { bubbles: true }));
                        }"#,
                        "arguments": [{ "value": value }],
                    })),
                )
                .await;
            self.release_object(&obj_id).await;
        }
        Ok(())
    }

    async fn type_text(&self, text: &str, delay_ms: u64) -> Result<(), EngineError> {
        let mut prev_cr = false;
        for ch in text.chars() {
            if ch == '\n' && prev_cr {
                prev_cr = false;
                continue;
            }
            prev_cr = ch == '\r';
            if ch == '\r' || ch == '\n' {
                self.key_press("Enter").await?;
            } else {
                let s = ch.to_string();
                let modifiers = self.mouse.lock().unwrap().modifiers;
                let (key, code, vk, _) = map_key_descriptor(&s);
                let mut down_params = json!({
                    "type": "keyDown",
                    "modifiers": modifiers,
                    "key": key,
                    "text": s,
                    "unmodifiedText": s,
                });
                let mut up_params = json!({
                    "type": "keyUp",
                    "modifiers": modifiers,
                    "key": key,
                });
                if !code.is_empty() {
                    down_params["code"] = json!(code);
                    up_params["code"] = json!(code);
                }
                if vk != 0 {
                    down_params["windowsVirtualKeyCode"] = json!(vk);
                    down_params["nativeVirtualKeyCode"] = json!(vk);
                    up_params["windowsVirtualKeyCode"] = json!(vk);
                    up_params["nativeVirtualKeyCode"] = json!(vk);
                }
                self.conn
                    .call(
                        Some(&self.cdp_session_id),
                        "Input.dispatchKeyEvent",
                        Some(down_params),
                    )
                    .await?;
                self.conn
                    .call(
                        Some(&self.cdp_session_id),
                        "Input.dispatchKeyEvent",
                        Some(up_params),
                    )
                    .await?;
            }
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
        }
        Ok(())
    }

    async fn key_press(&self, key_chord: &str) -> Result<(), EngineError> {
        let parsed = playright_engine::parse_key_chord(key_chord);
        let key_token = parsed.key;
        let self_mod = modifier_bit_for_token(key_token);
        let base_modifiers = self.mouse.lock().unwrap().modifiers | parsed.modifiers;
        let modifiers = base_modifiers | self_mod;

        let (key, code, vk, raw_text) = map_key_descriptor(key_token);
        let text = if modifiers & (2 | 4) != 0 {
            None
        } else if modifiers & 8 != 0 {
            raw_text.map(|t| if t.len() == 1 { t.to_ascii_uppercase() } else { t })
        } else {
            raw_text
        };
        let mut down_params = json!({
            "type": if text.is_some() { "keyDown" } else { "rawKeyDown" },
            "modifiers": modifiers,
            "key": key,
            "code": code,
            "windowsVirtualKeyCode": vk,
            "nativeVirtualKeyCode": vk,
        });
        if let Some(t) = text {
            down_params["text"] = json!(t);
            down_params["unmodifiedText"] = json!(t);
        }
        #[cfg(target_os = "macos")]
        {
            let cmds = mac_editing_commands(modifiers, &code);
            if !cmds.is_empty() {
                down_params["commands"] = json!(cmds);
            }
        }

        self.conn
            .call(
                Some(&self.cdp_session_id),
                "Input.dispatchKeyEvent",
                Some(down_params),
            )
            .await?;

        let up_res = self
            .conn
            .call(
                Some(&self.cdp_session_id),
                "Input.dispatchKeyEvent",
                Some(json!({
                    "type": "keyUp",
                    "modifiers": modifiers & !self_mod,
                    "key": key,
                    "code": code,
                    "windowsVirtualKeyCode": vk,
                    "nativeVirtualKeyCode": vk,
                })),
            )
            .await;
        // Playwright: press = down + up, so a modifier pressed this way ends released.
        self.mouse.lock().unwrap().modifiers &= !self_mod;
        up_res?;
        Ok(())
    }

    async fn key_down(&self, key_token: &str) -> Result<(), EngineError> {
        let mod_bit = modifier_bit_for_token(key_token);
        let modifiers = self.mouse.lock().unwrap().modifiers | mod_bit;
        let (key, code, vk, raw_text) = map_key_descriptor(key_token);
        let text = if modifiers & (2 | 4) != 0 {
            None
        } else if modifiers & 8 != 0 {
            raw_text.map(|t| if t.len() == 1 { t.to_ascii_uppercase() } else { t })
        } else {
            raw_text
        };
        let mut down_params = json!({
            "type": if text.is_some() { "keyDown" } else { "rawKeyDown" },
            "modifiers": modifiers,
            "key": key,
            "code": code,
            "windowsVirtualKeyCode": vk,
            "nativeVirtualKeyCode": vk,
        });
        if let Some(t) = text {
            down_params["text"] = json!(t);
            down_params["unmodifiedText"] = json!(t);
        }
        #[cfg(target_os = "macos")]
        {
            let cmds = mac_editing_commands(modifiers, &code);
            if !cmds.is_empty() {
                down_params["commands"] = json!(cmds);
            }
        }
        self.conn
            .call(
                Some(&self.cdp_session_id),
                "Input.dispatchKeyEvent",
                Some(down_params),
            )
            .await?;
        // Recorded only once the browser took the event.
        self.mouse.lock().unwrap().modifiers |= mod_bit;
        Ok(())
    }

    async fn key_up(&self, key_token: &str) -> Result<(), EngineError> {
        let mod_bit = modifier_bit_for_token(key_token);
        let modifiers = self.mouse.lock().unwrap().modifiers & !mod_bit;
        let (key, code, vk, _text) = map_key_descriptor(key_token);
        self.conn
            .call(
                Some(&self.cdp_session_id),
                "Input.dispatchKeyEvent",
                Some(json!({
                    "type": "keyUp",
                    "modifiers": modifiers,
                    "key": key,
                    "code": code,
                    "windowsVirtualKeyCode": vk,
                    "nativeVirtualKeyCode": vk,
                })),
            )
            .await?;
        self.mouse.lock().unwrap().modifiers &= !mod_bit;
        Ok(())
    }

    async fn insert_text(&self, text: &str) -> Result<(), EngineError> {
        self.conn
            .call(
                Some(&self.cdp_session_id),
                "Input.insertText",
                Some(json!({ "text": text })),
            )
            .await?;
        Ok(())
    }

    async fn select_options(
        &self,
        backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
        specs: &[SelectOptionSpec],
        fallback_values: &[String],
    ) -> Result<Vec<String>, EngineError> {
        let Some((obj_id, _)) = self
            .resolve_node_object_id(backend_node_id, fallback_css, None, None)
            .await?
        else {
            return Err(EngineError::coded(
                ErrorCode::ElementNotFound,
                "select element not found",
                false,
            ));
        };

        let res = self
            .conn
            .call(
                Some(&self.cdp_session_id),
                "Runtime.callFunctionOn",
                Some(json!({
                    "objectId": obj_id,
                    "functionDeclaration": SELECT_OPTIONS_FN_JS,
                    "arguments": [
                        { "value": specs },
                        { "value": fallback_values },
                    ],
                    "returnByValue": true,
                })),
            )
            .await;
        self.release_object(&obj_id).await;
        let res = res?;

        if let Some(exc) = res.get("exceptionDetails").filter(|v| !v.is_null()) {
            let msg = exc["exception"]["description"]
                .as_str()
                .or_else(|| exc["text"].as_str())
                .unwrap_or("selectOption failed");
            return Err(EngineError::coded(ErrorCode::ElementNotFound, msg, false));
        }

        let selected: Vec<String> = serde_json::from_value(res["result"]["value"].clone())
            .map_err(|_| {
                EngineError::coded(
                    ErrorCode::ElementNotFound,
                    "selectOption did not return selected options",
                    false,
                )
            })?;
        Ok(selected)
    }

    async fn set_checked(
        &self,
        x: f64,
        y: f64,
        backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
        checked: bool,
    ) -> Result<(), EngineError> {
        let Some((obj_id, _)) = self
            .resolve_node_object_id(backend_node_id, fallback_css, None, None)
            .await?
        else {
            return Err(EngineError::coded(
                ErrorCode::ElementNotFound,
                "checkbox/switch element not found",
                true,
            ));
        };

        let res = self
            .conn
            .call(
                Some(&self.cdp_session_id),
                "Runtime.callFunctionOn",
                Some(json!({
                    "objectId": obj_id,
                    "functionDeclaration": r#"function() {
                      if (typeof this.checked === 'boolean') return this.checked;
                      return this.getAttribute('aria-checked') === 'true';
                    }"#,
                    "returnByValue": true,
                })),
            )
            .await;
        self.release_object(&obj_id).await;
        let current = res?["result"]["value"].as_bool().unwrap_or(false);
        if current != checked {
            self.mouse_click(x, y, MouseButton::Left, 1).await?;
        }
        Ok(())
    }

    async fn set_input_files(
        &self,
        backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
        files: Vec<PathBuf>,
    ) -> Result<(), EngineError> {
        let Some((obj_id, Some(bnid))) = self
            .resolve_node_object_id(backend_node_id, fallback_css, None, None)
            .await?
        else {
            return Err(EngineError::coded(
                ErrorCode::ElementNotFound,
                "file input element not found",
                false,
            ));
        };
        self.release_object(&obj_id).await;
        let paths: Vec<String> = files
            .into_iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        self.conn
            .call(
                Some(&self.cdp_session_id),
                "DOM.setFileInputFiles",
                Some(json!({
                    "backendNodeId": bnid,
                    "files": paths,
                })),
            )
            .await?;
        Ok(())
    }

    async fn capture_trace_jpeg(&self, quality: u8) -> Result<Option<String>, EngineError> {
        let result = self
            .conn
            .call(
                Some(&self.cdp_session_id),
                "Page.captureScreenshot",
                Some(json!({ "format": "jpeg", "quality": quality, "fromSurface": true })),
            )
            .await?;
        Ok(result["data"].as_str().map(str::to_owned))
    }

    async fn capture_frame(&self, opts: CaptureOptions) -> Result<CapturedFrame, EngineError> {
        let vp = self.viewport.lock().await.clone();
        let (mut css_width, mut css_height) = (vp.width, vp.height);
        if opts.full_page {
            if let Ok(metrics) = self
                .conn
                .call(Some(&self.cdp_session_id), "Page.getLayoutMetrics", None)
                .await
            {
                let cw = metrics["cssContentSize"]["width"].as_f64().unwrap_or(0.0);
                let ch = metrics["cssContentSize"]["height"].as_f64().unwrap_or(0.0);
                if cw > 0.0 && ch > 0.0 {
                    css_width = cw.ceil() as u32;
                    css_height = ch.ceil() as u32;
                }
            }
        }
        let mut params = json!({
            "format": "png",
            "fromSurface": true,
        });
        if opts.full_page {
            params["captureBeyondViewport"] = json!(true);
        }
        if opts.omit_background {
            let _ = self
                .conn
                .call(
                    Some(&self.cdp_session_id),
                    "Emulation.setDefaultBackgroundColorOverride",
                    Some(json!({ "color": { "r": 0, "g": 0, "b": 0, "a": 0 } })),
                )
                .await;
        }
        let capture_res = self
            .conn
            .call(Some(&self.cdp_session_id), "Page.captureScreenshot", Some(params))
            .await;
        if opts.omit_background {
            let _ = self
                .conn
                .call(
                    Some(&self.cdp_session_id),
                    "Emulation.setDefaultBackgroundColorOverride",
                    Some(json!({})),
                )
                .await;
        }
        let res = capture_res?;
        let b64 = res["data"]
            .as_str()
            .ok_or_else(|| EngineError::Internal("missing screenshot base64 payload".into()))?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| EngineError::Internal(format!("screenshot base64 decode error: {e}")))?;
        let (width, height) = png_ihdr_dimensions(&bytes).unwrap_or((css_width, css_height));
        if opts.full_page && css_height == vp.height && height > width {
            let dpr = if vp.device_scale_factor > 0.0 {
                vp.device_scale_factor
            } else {
                (width as f64 / vp.width.max(1) as f64).max(1.0)
            };
            css_width = (width as f64 / dpr).round().max(1.0) as u32;
            css_height = (height as f64 / dpr).round().max(1.0) as u32;
        }
        Ok(CapturedFrame::Png {
            bytes,
            width,
            height,
            css_width,
            css_height,
        })
    }

    async fn print_to_pdf(&self, opts: &playright_protocol::PdfOpts) -> Result<Vec<u8>, EngineError> {
        let params = build_print_to_pdf_params(opts)?;
        let res = self
            .conn
            .call(Some(&self.cdp_session_id), "Page.printToPDF", Some(params))
            .await?;
        let b64 = res["data"]
            .as_str()
            .ok_or_else(|| EngineError::Internal("missing PDF base64 payload".into()))?;
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| EngineError::Internal(format!("PDF base64 decode error: {e}")))
    }

    async fn start_screencast(
        &self,
        max_width: u32,
        max_height: u32,
        quality: u8,
    ) -> Result<Option<tokio::sync::mpsc::Receiver<ScreencastFrame>>, EngineError> {
        let _ = self.stop_screencast().await;
        let mut raw_rx = self.conn.subscribe_session(&self.cdp_session_id);
        let (tx, rx) = tokio::sync::mpsc::channel::<ScreencastFrame>(64);
        let conn = self.conn.clone();
        let cdp_sid = self.cdp_session_id.clone();
        let started_at = std::time::Instant::now();
        let fallback_w = max_width.max(1);
        let fallback_h = max_height.max(1);

        let handle = tokio::spawn(async move {
            while let Some(ev) = raw_rx.recv().await {
                if ev.session_id.as_deref() != Some(cdp_sid.as_str())
                    || ev.method != "Page.screencastFrame"
                {
                    continue;
                }
                if let Some(frame_sid) = ev.params["sessionId"].as_i64() {
                    let ack_conn = conn.clone();
                    let ack_sid = cdp_sid.clone();
                    tokio::spawn(async move {
                        let _ = ack_conn
                            .call(
                                Some(&ack_sid),
                                "Page.screencastFrameAck",
                                Some(json!({ "sessionId": frame_sid })),
                            )
                            .await;
                    });
                }
                let Some(b64) = ev.params["data"].as_str() else {
                    continue;
                };
                let Ok(jpeg_bytes) =
                    base64::engine::general_purpose::STANDARD.decode(b64)
                else {
                    continue;
                };
                let width = ev.params["metadata"]["deviceWidth"]
                    .as_f64()
                    .map(|v| v.round().max(1.0) as u32)
                    .unwrap_or(fallback_w);
                let height = ev.params["metadata"]["deviceHeight"]
                    .as_f64()
                    .map(|v| v.round().max(1.0) as u32)
                    .unwrap_or(fallback_h);
                let timestamp_ms = started_at.elapsed().as_millis() as u64;
                let frame = ScreencastFrame {
                    jpeg_bytes,
                    width,
                    height,
                    timestamp_ms,
                };
                match tx.try_send(frame) {
                    Ok(()) | Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {}
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
        });

        let params = json!({
            "format": "jpeg",
            "quality": quality.clamp(1, 100),
            "maxWidth": max_width.max(1),
            "maxHeight": max_height.max(1),
            "everyNthFrame": 1,
        });
        if let Err(e) = self
            .conn
            .call(Some(&self.cdp_session_id), "Page.startScreencast", Some(params))
            .await
        {
            handle.abort();
            return Err(e);
        }

        *self.screencast_task.lock().await = Some(handle);
        Ok(Some(rx))
    }

    async fn stop_screencast(&self) -> Result<(), EngineError> {
        if let Some(handle) = self.screencast_task.lock().await.take() {
            handle.abort();
        }
        let _ = self
            .conn
            .call(Some(&self.cdp_session_id), "Page.stopScreencast", None)
            .await;
        Ok(())
    }

    async fn capture_page_state(
        &self,
    ) -> Result<(Vec<OriginStorageSnapshot>, ScrollSnapshot, Vec<FormFieldDraft>, bool), EngineError>
    {
        let val = self.eval_json(CAPTURE_PAGE_STATE_JS, false).await?;
        let origin = val["origin"].as_str().unwrap_or_default().to_string();
        let local_storage: BTreeMap<String, String> =
            serde_json::from_value(val["local_storage"].clone()).unwrap_or_default();
        let session_storage: BTreeMap<String, String> =
            serde_json::from_value(val["session_storage"].clone()).unwrap_or_default();

        let mut origins = Vec::new();
        if !origin.is_empty() && origin != "null" && (!local_storage.is_empty() || !session_storage.is_empty()) {
            origins.push(OriginStorageSnapshot {
                origin,
                local_storage,
                session_storage,
            });
        }

        let scroll = ScrollSnapshot {
            window_x: val["window_x"].as_f64().unwrap_or(0.0),
            window_y: val["window_y"].as_f64().unwrap_or(0.0),
        };
        let drafts: Vec<FormFieldDraft> =
            serde_json::from_value(val["form_drafts"].clone()).unwrap_or_default();
        let dirty_warn = val["dirty_live_state_warning"].as_bool().unwrap_or(false);
        Ok((origins, scroll, drafts, dirty_warn))
    }

    async fn extract_framework_overlay(&self) -> Result<Option<(String, String)>, EngineError> {
        let val = self.eval_json(EXTRACT_OVERLAY_JS, false).await?;
        if val.is_null() {
            return Ok(None);
        }
        let framework = val["framework"].as_str().unwrap_or("unknown").to_string();
        let message = val["message"].as_str().unwrap_or_default().to_string();
        if message.is_empty() {
            Ok(None)
        } else {
            Ok(Some((framework, message)))
        }
    }

    async fn wait_for_raf(&self, count: u8) -> Result<(), EngineError> {
        if !self.javascript_enabled {
            tokio::time::sleep(Duration::from_millis((count as u64 * 16).max(16))).await;
            return Ok(());
        }
        let js = playright_engine::dom_js::build_wait_for_raf_js(count);
        let _ = self.eval_json(&js, true).await?;
        Ok(())
    }

    async fn settle_probe(
        &self,
        ignore_patterns: &[String],
    ) -> Result<SettleStateSnapshot, EngineError> {
        let mut builder = GlobSetBuilder::new();
        for pat in ignore_patterns {
            if let Ok(g) = Glob::new(pat) {
                builder.add(g);
            }
        }
        let globset: GlobSet = builder.build().unwrap_or_else(|_| GlobSet::empty());

        let pending_descriptions = {
            let guard = self.telemetry.lock().await;
            guard
                .in_flight
                .values()
                .filter(|req| {
                    let rt = req.resource_type.as_str();
                    if rt == "WebSocket" || rt == "EventSource" {
                        return false;
                    }
                    !globset.is_match(&req.url)
                })
                .map(|req| format!("{} {}", req.method, req.url))
                .collect::<Vec<_>>()
        };

        let val = self
            .eval_json(playright_engine::dom_js::SETTLE_PROBE_JS, false)
            .await
            .unwrap_or_else(|_| json!({ "last": 0.0, "now": 1000.0, "anims": 0 }));

        Ok(SettleStateSnapshot {
            tracked_in_flight: pending_descriptions.len(),
            last_dom_mutation_ms: val["last"].as_f64().unwrap_or(0.0),
            now_ms: val["now"].as_f64().unwrap_or(1000.0),
            pending_descriptions,
            finite_animations_running: val["anims"].as_u64().unwrap_or(0) as usize,
        })
    }

    fn subscribe_events(&self) -> broadcast::Receiver<EngineRawEvent> {
        self.events_tx.subscribe()
    }

    async fn committed_url(&self) -> Option<(String, u64)> {
        self.conn.main_frame_url(&self.cdp_session_id)
    }

    async fn guard_hit_target(&self) -> Result<Option<Box<dyn HitGuard + '_>>, EngineError> {
        // Subscribed before the click: its navigation request must not be missed.
        let rx = self.conn.subscribe_session(&self.cdp_session_id);
        let installed = self
            .eval_internal_json(playright_engine::HIT_GUARD_INSTALL_JS, false)
            .await?;
        Ok((installed.as_str() == Some("installed"))
            .then(|| Box::new(CdpHitGuard { page: self, rx }) as Box<dyn HitGuard + '_>))
    }

    fn navigation_signals(&self) -> Box<dyn NavigationSignals + '_> {
        Box::new(CdpNavigationSignals {
            page: self,
            rx: self.conn.subscribe_session(&self.cdp_session_id),
        })
    }

    async fn apply_emulation(
        &self,
        color_scheme: Option<&str>,
        locale: Option<&str>,
        timezone_id: Option<&str>,
    ) -> Result<(), EngineError> {
        if let Some(cs) = color_scheme {
            self.emulate_media(None, Some(cs), None, None, None).await?;
        }
        if let Some(loc) = locale {
            // `setLocaleOverride` only drives Intl/ICU formatting. `navigator.language(s)` and
            // the Accept-Language header follow the user-agent override's `acceptLanguage`.
            self.conn
                .call(
                    Some(&self.cdp_session_id),
                    "Emulation.setLocaleOverride",
                    Some(json!({ "locale": loc })),
                )
                .await
                .map_err(|e| {
                    EngineError::coded(
                        ErrorCode::InvalidRequest,
                        format!("locale '{loc}' was rejected by the browser: {e}"),
                        false,
                    )
                })?;
            let ua_params = if let Some(ref custom_ua) = self.user_agent {
                json!({
                    "userAgent": custom_ua,
                    "acceptLanguage": loc,
                })
            } else {
                let user_agent = self
                    .eval_json("navigator.userAgent", false)
                    .await
                    .ok()
                    .and_then(|v| v.as_str().map(ToString::to_string))
                    .filter(|ua| !ua.is_empty());
                // Overriding the user agent drops the client hints (`navigator.userAgentData`,
                // `Sec-CH-UA*`) unless they are passed back: read them and send them along.
                let mut ua_metadata = self
                    .eval_json(UA_METADATA_JS, true)
                    .await
                    .ok()
                    .filter(|v| v.is_object());
                // The page is often still `about:blank` here, where the hints are not exposed
                // (not a secure context): rebuild them from the browser's own version.
                if ua_metadata.is_none() {
                    if let (Some(ua), Ok(version)) = (
                        user_agent.as_deref(),
                        self.conn.call(None, "Browser.getVersion", None).await,
                    ) {
                        ua_metadata = derive_ua_metadata(
                            ua,
                            version["product"].as_str().unwrap_or_default(),
                            Some(self.binary_path.as_ref()),
                            host_os_version(),
                        );
                    }
                }
                let Some(user_agent) = user_agent else {
                    return Err(EngineError::coded(
                        ErrorCode::EngineUnavailable,
                        "could not read the current user agent to apply the locale".to_string(),
                        true,
                    ));
                };
                ua_override_params(&user_agent, loc, ua_metadata)
            };
            self.conn
                .call(
                    Some(&self.cdp_session_id),
                    "Emulation.setUserAgentOverride",
                    Some(ua_params.clone()),
                )
                .await?;
            let oopifs: Vec<String> = {
                let mut guard = self.telemetry.lock().await;
                guard.worker_locale = Some(loc.to_string());
                guard.worker_ua_override = Some(ua_params.clone());
                guard.oopif_sessions.keys().cloned().collect()
            };
            for osid in oopifs {
                let _ = self
                    .conn
                    .call(
                        Some(&osid),
                        "Emulation.setLocaleOverride",
                        Some(json!({ "locale": loc })),
                    )
                    .await;
                let _ = self
                    .conn
                    .call(
                        Some(&osid),
                        "Emulation.setUserAgentOverride",
                        Some(ua_params.clone()),
                    )
                    .await;
            }
        }
        if let Some(tz) = timezone_id {
            self.conn
                .call(
                    Some(&self.cdp_session_id),
                    "Emulation.setTimezoneOverride",
                    Some(json!({ "timezoneId": tz })),
                )
                .await
                .map_err(|e| {
                    EngineError::coded(
                        ErrorCode::InvalidRequest,
                        format!("timezone '{tz}' was rejected by the browser: {e}"),
                        false,
                    )
                })?;
            let oopifs: Vec<String> = {
                let mut guard = self.telemetry.lock().await;
                guard.worker_timezone = Some(tz.to_string());
                guard.oopif_sessions.keys().cloned().collect()
            };
            for osid in oopifs {
                let _ = self
                    .conn
                    .call(
                        Some(&osid),
                        "Emulation.setTimezoneOverride",
                        Some(json!({ "timezoneId": tz })),
                    )
                    .await;
            }
        }
        Ok(())
    }

    async fn response_body(&self, request_id: &str) -> Result<(String, bool), EngineError> {
        // The body only exists once loading finished; a response observed at header time may
        // need a moment.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            match self
                .conn
                .call_with_timeout(
                    Some(&self.cdp_session_id),
                    "Network.getResponseBody",
                    Some(json!({ "requestId": request_id })),
                    deadline
                        .saturating_duration_since(tokio::time::Instant::now())
                        .clamp(Duration::from_millis(250), Duration::from_secs(2)),
                )
                .await
            {
                Ok(v) => {
                    return Ok((
                        v["body"].as_str().unwrap_or_default().to_string(),
                        v["base64Encoded"].as_bool().unwrap_or(false),
                    ));
                }
                Err(err) => {
                    // Only "no body for this request" is worth waiting for (Chrome answers it
                    // both before loading finished and for an unknown id); a closed target or
                    // any other error will never succeed.
                    let msg = err.to_string().to_ascii_lowercase();
                    let pending = msg.contains("no data found") || msg.contains("no resource with given identifier");
                    if !pending || tokio::time::Instant::now() >= deadline {
                        return Err(EngineError::coded(
                            ErrorCode::InvalidRequest,
                            format!(
                                "response body is no longer available (the page navigated away or the \
                                 browser evicted it): {err}"
                            ),
                            false,
                        ));
                    }
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
            }
        }
    }

    async fn cdp_session_attach(&self) -> Result<String, EngineError> {
        let res = self
            .conn
            .call(
                None,
                "Target.attachToTarget",
                Some(json!({ "targetId": self.target_id, "flatten": true })),
            )
            .await?;
        let id = res["sessionId"]
            .as_str()
            .ok_or_else(|| EngineError::Internal("Target.attachToTarget returned no sessionId".into()))?
            .to_string();
        // `transport::dispatch_incoming` pre-registers `id` before resolving `Target.attachToTarget`,
        // so `subscribe_session` drains any early events in arrival order without gaps.
        let rx = self.conn.subscribe_session(&id);
        self.raw_sessions
            .lock()
            .await
            .insert(id.clone(), Arc::new(RawCdpSession::new(rx)));
        Ok(id)
    }

    async fn cdp_session_send(
        &self,
        cdp_session_id: &str,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, EngineError> {
        let session = self.raw_session(cdp_session_id).await?;
        if session.check_detached(cdp_session_id).await {
            return Err(raw_cdp_session_detached(Some(method)));
        }
        self.conn
            .call(Some(cdp_session_id), method, params)
            .await
            .map_err(|err| match err {
                EngineError::Coded { code, message, retryable } => EngineError::Coded {
                    code,
                    message: format!("Protocol error ({method}): {message}"),
                    retryable,
                },
                EngineError::Internal(message) => {
                    EngineError::Internal(format!("Protocol error ({method}): {message}"))
                }
                other => other,
            })
    }

    async fn cdp_session_poll(
        &self,
        cdp_session_id: &str,
        after_seq: u64,
        timeout_ms: u64,
    ) -> Result<(Vec<Value>, bool), EngineError> {
        let session = self.raw_session(cdp_session_id).await?;
        Ok(session.poll(Some(cdp_session_id), after_seq, timeout_ms).await)
    }

    async fn cdp_session_detach(&self, cdp_session_id: &str) -> Result<(), EngineError> {
        if self.raw_sessions.lock().await.remove(cdp_session_id).is_some() {
            self.conn.remove_session(cdp_session_id);
            // Already gone when the page closed: nothing left to detach.
            let _ = self
                .conn
                .call(None, "Target.detachFromTarget", Some(json!({ "sessionId": cdp_session_id })))
                .await;
        }
        Ok(())
    }

    async fn emulate_media(
        &self,
        media: Option<&str>,
        color_scheme: Option<&str>,
        reduced_motion: Option<&str>,
        forced_colors: Option<&str>,
        contrast: Option<&str>,
    ) -> Result<(), EngineError> {
        // CDP replaces the whole emulated-media state on each call, so the page keeps the merged
        // state: `Some("null")` clears a dimension, `None` keeps what was set before.
        let (params, oopifs) = {
            let mut guard = self.telemetry.lock().await;
            guard
                .media_emulation
                .apply(media, color_scheme, reduced_motion, forced_colors, contrast);
            let oopifs: Vec<String> = guard.oopif_sessions.keys().cloned().collect();
            (guard.media_emulation.cdp_params(), oopifs)
        };
        self.conn
            .call(
                Some(&self.cdp_session_id),
                "Emulation.setEmulatedMedia",
                Some(params.clone()),
            )
            .await?;
        for osid in oopifs {
            let _ = self
                .conn
                .call(
                    Some(&osid),
                    "Emulation.setEmulatedMedia",
                    Some(params.clone()),
                )
                .await;
        }
        Ok(())
    }

    async fn resolve_strict_locator_for_action(
        &self,
        chain: &LocatorChain,
        mode: LocatorMode,
        timeout_ms: u64,
    ) -> Result<ActionPointResult, EngineError> {
        let val = if !self.javascript_enabled {
            let script = build_resolve_strict_locator_sync_js(chain, mode);
            let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
            let mut last_val = json!({ "status": "not_found" });
            loop {
                match self.eval_json_with_timeout(&script, true, 5_000).await {
                    Ok(v) => {
                        let st = v["status"].as_str().unwrap_or("not_found");
                        if st == "ready" || st == "strict_violation" || timeout_ms == 0 {
                            break v;
                        }
                        last_val = v;
                    }
                    Err(err) if Self::is_nav_interrupted(&err) => {
                        if tokio::time::Instant::now() >= deadline {
                            return Ok(ActionPointResult::NotFound);
                        }
                    }
                    Err(err) => return Err(err),
                }
                if tokio::time::Instant::now() >= deadline {
                    break last_val;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        } else {
            match self
                .eval_with_nav_retry(timeout_ms, |rem| {
                    build_resolve_strict_locator_js(chain, mode, rem)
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
        let status = val["status"].as_str().unwrap_or("not_found");
        match status {
            "ready" => {
                let x = val["x"].as_f64().unwrap_or(0.0);
                let y = val["y"].as_f64().unwrap_or(0.0);
                let bnid = if let Ok(ev) = self
                    .conn
                    .call(
                        Some(&self.cdp_session_id),
                        "Runtime.evaluate",
                        Some(json!({ "expression": "window.__pr_loc_target", "returnByValue": false })),
                    )
                    .await
                {
                    if let Some(obj_id) = ev["result"]["objectId"].as_str() {
                        let described = self
                            .conn
                            .call(
                                Some(&self.cdp_session_id),
                                "DOM.describeNode",
                                Some(json!({ "objectId": obj_id })),
                            )
                            .await
                            .ok()
                            .and_then(|d| d["node"]["backendNodeId"].as_i64());
                        self.release_object(obj_id).await;
                        described
                    } else {
                        None
                    }
                } else {
                    None
                };
                Ok(ActionPointResult::Ready {
                    x,
                    y,
                    backend_node_id: bnid,
                })
            }
            "strict_violation" => {
                let count = val["count"].as_u64().unwrap_or(2);
                let previews = val["previews"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                Err(EngineError::coded(
                    ErrorCode::StrictModeViolation,
                    format!("strict mode violation: locator matched {count} elements ({previews})"),
                    false,
                ))
            }
            "not_visible" => Ok(ActionPointResult::NotVisible),
            "disabled" => Ok(ActionPointResult::Disabled),
            "obscured" => Ok(ActionPointResult::Obscured {
                blocker: val["blocker"].as_str().unwrap_or("unknown").to_string(),
            }),
            _ => Ok(ActionPointResult::NotFound),
        }
    }

    async fn query_locator(
        &self,
        chain: Option<&LocatorChain>,
        query: &LocatorQueryKind,
        timeout_ms: u64,
    ) -> Result<Value, EngineError> {
        let val = if !self.javascript_enabled {
            let script = build_query_locator_js(chain, query, 0);
            let immediate_only = matches!(
                query,
                LocatorQueryKind::PageUrl
                    | LocatorQueryKind::PageTitle
                    | LocatorQueryKind::PageContent
                    | LocatorQueryKind::Count
                    | LocatorQueryKind::EvaluateAll { .. }
            );
            let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
            let mut last_val = json!({ "not_found": true });
            loop {
                match self.eval_json_with_timeout(&script, true, 5_000).await {
                    Ok(v) => {
                        if immediate_only
                            || v["ok"].as_bool().unwrap_or(false)
                            || v["strict_violation"].as_bool().unwrap_or(false)
                            || timeout_ms == 0
                        {
                            break v;
                        }
                        last_val = v;
                    }
                    Err(err) if Self::is_nav_interrupted(&err) => {
                        if tokio::time::Instant::now() >= deadline {
                            match query {
                                LocatorQueryKind::Count => return Ok(json!(0)),
                                LocatorQueryKind::IsVisible
                                | LocatorQueryKind::IsEnabled
                                | LocatorQueryKind::IsChecked => return Ok(Value::Bool(false)),
                                _ => {
                                    return Err(EngineError::coded(
                                        ErrorCode::ElementNotFound,
                                        format!(
                                            "locator query interrupted across navigation: {err}"
                                        ),
                                        true,
                                    ));
                                }
                            }
                        }
                    }
                    Err(err) => return Err(err),
                }
                if tokio::time::Instant::now() >= deadline {
                    break last_val;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        } else {
            match self
                .eval_with_nav_retry(timeout_ms, |rem| build_query_locator_js(chain, query, rem))
                .await
            {
                Ok(v) => v,
                Err(err) if Self::is_nav_interrupted(&err) => match query {
                    LocatorQueryKind::Count => return Ok(json!(0)),
                    LocatorQueryKind::IsVisible
                    | LocatorQueryKind::IsEnabled
                    | LocatorQueryKind::IsChecked => return Ok(Value::Bool(false)),
                    _ => {
                        return Err(EngineError::coded(
                            ErrorCode::ElementNotFound,
                            format!("locator query interrupted across navigation: {err}"),
                            true,
                        ));
                    }
                },
                Err(err) => return Err(err),
            }
        };
        if matches!(
            query,
            LocatorQueryKind::PageUrl
                | LocatorQueryKind::PageTitle
                | LocatorQueryKind::PageContent
                | LocatorQueryKind::Count
        ) {
            return Ok(val);
        }
        if val["strict_violation"].as_bool().unwrap_or(false) {
            let count = val["count"].as_u64().unwrap_or(2);
            let previews = val["previews"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            return Err(EngineError::coded(
                ErrorCode::StrictModeViolation,
                format!("strict mode violation: locator matched {count} elements ({previews})"),
                false,
            ));
        }
        if val["not_found"].as_bool().unwrap_or(false) {
            return Err(EngineError::coded(
                ErrorCode::ElementNotFound,
                "locator matched 0 elements".to_string(),
                true,
            ));
        }
        Ok(val["value"].clone())
    }

    async fn eval_locator_assertion(
        &self,
        chain: &LocatorChain,
        assertion: &LocatorAssertionKind,
        negate: bool,
        timeout_ms: u64,
    ) -> Result<AssertionOutcome, EngineError> {
        let val = if !self.javascript_enabled {
            let script = build_assert_locator_js(chain, assertion, negate, 0);
            let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
            let mut last_val = json!({ "passed": false, "message": "assertion failed" });
            loop {
                match self.eval_json_with_timeout(&script, true, 5_000).await {
                    Ok(v) => {
                        if v["passed"].as_bool().unwrap_or(false)
                            || v["fatal"].as_bool().unwrap_or(false)
                            || timeout_ms == 0
                        {
                            break v;
                        }
                        last_val = v;
                    }
                    Err(err) if Self::is_nav_interrupted(&err) => {
                        if tokio::time::Instant::now() >= deadline {
                            return Ok(AssertionOutcome {
                                passed: false,
                                strict_violation: false,
                                message: format!(
                                    "locator assertion timed out across navigation: {err}"
                                ),
                                expected: None,
                                actual: None,
                            });
                        }
                    }
                    Err(err) => return Err(err),
                }
                if tokio::time::Instant::now() >= deadline {
                    break last_val;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        } else {
            match self
                .eval_with_nav_retry(timeout_ms, |rem| {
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
            }
        };
        Ok(AssertionOutcome {
            passed: val["passed"].as_bool().unwrap_or(false),
            strict_violation: val["strict_violation"].as_bool().unwrap_or(false),
            message: val["message"].as_str().unwrap_or("assertion failed").to_string(),
            expected: val["expected"].as_str().map(ToString::to_string),
            actual: val["actual"].as_str().map(ToString::to_string),
        })
    }

    async fn eval_page_assertion(
        &self,
        assertion: &PageAssertionKind,
        negate: bool,
        timeout_ms: u64,
    ) -> Result<AssertionOutcome, EngineError> {
        let script = build_assert_page_once_js(assertion, negate);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let mut last_outcome: Option<AssertionOutcome> = None;

        loop {
            match self.eval_json(&script, false).await {
                Ok(val) => {
                    let outcome = AssertionOutcome {
                        passed: val["passed"].as_bool().unwrap_or(false),
                        strict_violation: false,
                        message: val["message"]
                            .as_str()
                            .unwrap_or("assertion failed")
                            .to_string(),
                        expected: val["expected"].as_str().map(ToString::to_string),
                        actual: val["actual"].as_str().map(ToString::to_string),
                    };

                    if negate {
                        let rs = val["rs"].as_str().unwrap_or("complete");
                        let url_now = val["url"].as_str().unwrap_or("");
                        let title_now = val["title"].as_str().unwrap_or("");
                        let has_body = val["hasBody"].as_bool().unwrap_or(true);
                        let has_title_el = val["hasTitleEl"].as_bool().unwrap_or(false);
                        let blank_loading = rs == "loading"
                            && (url_now.is_empty() || url_now == "about:blank");
                        let title_loading = matches!(assertion, PageAssertionKind::ToHaveTitle { .. })
                            && rs == "loading"
                            && title_now.is_empty()
                            && !has_title_el
                            && !has_body;
                        if blank_loading || title_loading {
                            if tokio::time::Instant::now() < deadline {
                                tokio::time::sleep(Duration::from_millis(25)).await;
                                continue;
                            }
                            return Ok(AssertionOutcome {
                                passed: false,
                                strict_violation: false,
                                message: "page still loading initial document before negated assertion settled"
                                    .to_string(),
                                expected: outcome.expected,
                                actual: outcome.actual,
                            });
                        }
                    }

                    if outcome.passed || tokio::time::Instant::now() >= deadline {
                        return Ok(outcome);
                    }
                    last_outcome = Some(outcome);
                }
                Err(err) if matches!(err, EngineError::Disconnected(_)) => return Err(err),
                Err(err) => {
                    if tokio::time::Instant::now() >= deadline {
                        if let Some(outcome) = last_outcome {
                            return Ok(outcome);
                        }
                        let actual = match assertion {
                            PageAssertionKind::ToHaveUrl { .. } => self.current_url().await.ok(),
                            PageAssertionKind::ToHaveTitle { .. } => self.current_title().await.ok(),
                        };
                        return Ok(AssertionOutcome {
                            passed: false,
                            strict_violation: false,
                            message: format!("page assertion failed: {err}"),
                            expected: None,
                            actual,
                        });
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn locator_bounding_boxes(
        &self,
        chains: &[LocatorChain],
    ) -> Result<Vec<Option<ElementBoundingBox>>, EngineError> {
        if chains.is_empty() {
            return Ok(Vec::new());
        }
        let script = build_bounding_boxes_js(chains);
        let val = self.eval_json(&script, false).await?;
        let boxes: Vec<Option<ElementBoundingBox>> =
            serde_json::from_value(val).unwrap_or_else(|_| vec![None; chains.len()]);
        Ok(boxes)
    }

    async fn target_is_secret(
        &self,
        backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
    ) -> Result<bool, EngineError> {
        let Some((obj_id, _)) = self
            .resolve_node_object_id(backend_node_id, fallback_css, None, None)
            .await?
        else {
            return Err(EngineError::coded(
                ErrorCode::ElementNotFound,
                "action target is gone".to_string(),
                false,
            ));
        };
        let decl = format!(
            "function() {{ return {}(this); }}",
            playright_engine::dom_js::SECRET_FIELD_FN_JS
        );
        let res = self
            .conn
            .call(
                Some(&self.cdp_session_id),
                "Runtime.callFunctionOn",
                Some(json!({
                    "objectId": obj_id,
                    "functionDeclaration": decl,
                    "returnByValue": true,
                })),
            )
            .await;
        self.release_object(&obj_id).await;
        res?["result"]["value"].as_bool().ok_or_else(|| {
            EngineError::coded(
                ErrorCode::InvalidRequest,
                "secret-field classification returned no verdict".to_string(),
                false,
            )
        })
    }

    async fn focused_field_is_secret(&self, after_press: bool) -> Result<bool, EngineError> {
        let expr = playright_engine::dom_js::focused_field_probe_for_cdp_js(after_press);
        let ev = self
            .conn
            .call(
                Some(&self.cdp_session_id),
                "Runtime.evaluate",
                Some(json!({
                    "expression": expr,
                    "returnByValue": false,
                })),
            )
            .await?;
        if ev.get("exceptionDetails").is_some() {
            return Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                "focused secret-field probe threw an exception".to_string(),
                false,
            ));
        }
        if ev["result"]["type"].as_str() == Some("boolean") {
            return ev["result"]["value"].as_bool().ok_or_else(|| {
                EngineError::coded(
                    ErrorCode::InvalidRequest,
                    "focused secret-field probe returned invalid boolean".to_string(),
                    false,
                )
            });
        }
        let Some(obj_id) = ev["result"]["objectId"].as_str() else {
            return Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                "focused secret-field probe returned neither boolean nor node".to_string(),
                false,
            ));
        };
        let desc = self
            .conn
            .call(
                Some(&self.cdp_session_id),
                "DOM.describeNode",
                Some(json!({
                    "objectId": obj_id,
                    "depth": 0,
                    "pierce": true,
                })),
            )
            .await;
        self.release_object(obj_id).await;
        let desc = desc?;
        let has_closed_shadow = desc["node"]["shadowRoots"]
            .as_array()
            .is_some_and(|roots| {
                roots
                    .iter()
                    .any(|r| r["shadowRootType"].as_str() == Some("closed"))
            });
        Ok(has_closed_shadow)
    }

    async fn extract_resilient_ts_locator(
        &self,
        backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
    ) -> Result<Option<String>, EngineError> {
        let Some((obj_id, _)) = self
            .resolve_node_object_id(backend_node_id, fallback_css, None, None)
            .await?
        else {
            return Ok(fallback_css.map(|c| {
                format!(
                    "page.locator({})",
                    serde_json::to_string(c).unwrap_or_default()
                )
            }));
        };

        let res = self
            .conn
            .call(
                Some(&self.cdp_session_id),
                "Runtime.callFunctionOn",
                Some(json!({
                    "objectId": obj_id,
                    "functionDeclaration": extract_resilient_selector_fn_js(),
                    "arguments": [{ "value": fallback_css }],
                    "returnByValue": true,
                })),
            )
            .await;
        self.release_object(&obj_id).await;
        let res = res?;

        Ok(res["result"]["value"].as_str().map(ToString::to_string))
    }

    async fn set_fetch_patterns(&self, patterns: Vec<String>) -> Result<(), EngineError> {
        if patterns.is_empty() {
            let fallback_fetch = self
                .http_credentials
                .as_ref()
                .map(fetch_enable_params_for_auth);
            let (drained, oopif_sids) = {
                let mut guard = self.telemetry.lock().await;
                guard.has_user_routes = false;
                guard.active_fetch_params = fallback_fetch.clone();
                let items: Vec<InterceptedRequestPayload> =
                    guard.intercept_queue.drain(..).collect();
                let mut drained = Vec::with_capacity(items.len());
                for item in items {
                    guard.settle_intercept(&item.intercept_id, None);
                    let auth_hdrs = guard
                        .pending_auth_intercept_headers
                        .remove(&item.intercept_id);
                    let target_sid = guard
                        .intercept_sessions
                        .remove(&item.intercept_id)
                        .unwrap_or_else(|| self.cdp_session_id.clone());
                    drained.push((item, auth_hdrs, target_sid));
                }
                guard.pending_auth_intercept_headers.clear();
                guard.intercept_sessions.clear();
                let oopifs: Vec<String> = guard.oopif_sessions.keys().cloned().collect();
                (drained, oopifs)
            };
            for (item, auth_hdrs, target_sid) in drained {
                let mut params = json!({ "requestId": item.intercept_id });
                if let Some(hdrs) = auth_hdrs {
                    let cdp_headers: Vec<Value> = hdrs
                        .into_iter()
                        .map(|(name, value)| json!({ "name": name, "value": value }))
                        .collect();
                    params["headers"] = json!(cdp_headers);
                }
                let _ = self
                    .conn
                    .call(Some(&target_sid), "Fetch.continueRequest", Some(params))
                    .await;
            }
            if let Some(auth_params) = fallback_fetch {
                let _ = self
                    .conn
                    .call(
                        Some(&self.cdp_session_id),
                        "Fetch.enable",
                        Some(auth_params.clone()),
                    )
                    .await;
                for osid in oopif_sids {
                    let _ = self
                        .conn
                        .call(Some(&osid), "Fetch.enable", Some(auth_params.clone()))
                        .await;
                }
            } else {
                let _ = self
                    .conn
                    .call(Some(&self.cdp_session_id), "Fetch.disable", None)
                    .await;
                for osid in oopif_sids {
                    let _ = self.conn.call(Some(&osid), "Fetch.disable", None).await;
                }
            }
            return Ok(());
        }
        let mut merged_patterns = patterns;
        if let Some(auth_pattern) = self
            .http_credentials
            .as_ref()
            .and_then(auth_origin_url_pattern)
        {
            if !merged_patterns.iter().any(|p| p == &auth_pattern) {
                merged_patterns.push(auth_pattern);
            }
        }
        let mut cdp_patterns: Vec<Value> = merged_patterns
            .into_iter()
            .map(|p| json!({ "urlPattern": p, "requestStage": "Request" }))
            .collect();
        if cdp_patterns.is_empty() && self.http_credentials.is_some() {
            cdp_patterns.push(json!({ "urlPattern": "*", "requestStage": "Request" }));
        }
        let enable_params = json!({
            "patterns": cdp_patterns,
            "handleAuthRequests": self.http_credentials.is_some(),
        });
        let oopif_sids: Vec<String> = {
            let mut guard = self.telemetry.lock().await;
            guard.has_user_routes = true;
            guard.active_fetch_params = Some(enable_params.clone());
            guard.oopif_sessions.keys().cloned().collect()
        };
        self.conn
            .call(
                Some(&self.cdp_session_id),
                "Fetch.enable",
                Some(enable_params.clone()),
            )
            .await?;
        for osid in oopif_sids {
            let _ = self
                .conn
                .call(Some(&osid), "Fetch.enable", Some(enable_params.clone()))
                .await;
        }
        Ok(())
    }

    async fn poll_route_intercept(
        &self,
        timeout_ms: u64,
    ) -> Result<Option<InterceptedRequestPayload>, EngineError> {
        Ok(poll_telemetry_queue(
            &self.telemetry,
            timeout_ms,
            |g| g.intercept_queue.pop_front(),
            |g| Arc::clone(&g.intercept_notify),
        )
        .await)
    }

    async fn resolve_route_intercept(
        &self,
        intercept_id: &str,
        resolution: RouteResolution,
    ) -> Result<(), EngineError> {
        // Before the request goes on: its response may be reported as soon as it does.
        let (pending_auth_headers, target_sid) = {
            let mut guard = self.telemetry.lock().await;
            let rewritten_url = match &resolution {
                RouteResolution::Continue { url, .. } => url.as_deref(),
                _ => None,
            };
            guard.settle_intercept(intercept_id, rewritten_url);
            let auth = guard.pending_auth_intercept_headers.remove(intercept_id);
            let sid = guard
                .intercept_sessions
                .remove(intercept_id)
                .unwrap_or_else(|| self.cdp_session_id.clone());
            (auth, sid)
        };
        match resolution {
            RouteResolution::Fulfill {
                status,
                headers,
                body_base64,
            } => {
                let cdp_headers: Vec<Value> = headers
                    .into_iter()
                    .map(|(name, value)| json!({ "name": name, "value": value }))
                    .collect();
                let mut params = json!({
                    "requestId": intercept_id,
                    "responseCode": status,
                    "responseHeaders": cdp_headers,
                });
                if let Some(b64) = body_base64 {
                    params["body"] = json!(b64);
                }
                let _ = self
                    .conn
                    .call(Some(&target_sid), "Fetch.fulfillRequest", Some(params))
                    .await;
            }
            RouteResolution::Abort { error_reason } => {
                let reason = error_reason.unwrap_or_else(|| "Aborted".to_string());
                let _ = self
                    .conn
                    .call(
                        Some(&target_sid),
                        "Fetch.failRequest",
                        Some(json!({
                            "requestId": intercept_id,
                            "errorReason": reason,
                        })),
                    )
                    .await;
            }
            RouteResolution::Continue {
                url,
                method,
                headers,
                post_data_base64,
            } => {
                let mut params = json!({ "requestId": intercept_id });
                let target_origin_matches = match (url.as_deref(), self.http_credentials.as_ref()) {
                    (Some(rewritten), Some(creds)) => creds
                        .origin
                        .as_deref()
                        .is_none_or(|o| origins_match(o, rewritten)),
                    _ => true,
                };
                if let Some(u) = url {
                    params["url"] = json!(u);
                }
                if let Some(m) = method {
                    params["method"] = json!(m);
                }
                let effective_headers = match (headers, pending_auth_headers) {
                    (Some(mut hdrs), Some(auth_hdrs)) => {
                        if target_origin_matches
                            && !hdrs.keys().any(|k| k.eq_ignore_ascii_case("authorization"))
                        {
                            if let Some(auth_val) = auth_hdrs.get("Authorization") {
                                hdrs.insert("Authorization".to_string(), auth_val.clone());
                            }
                        }
                        Some(hdrs)
                    }
                    (Some(hdrs), None) => Some(hdrs),
                    (None, Some(auth_hdrs)) if target_origin_matches => Some(auth_hdrs),
                    (None, _) => None,
                };
                if let Some(hdrs) = effective_headers {
                    let cdp_headers: Vec<Value> = hdrs
                        .into_iter()
                        .map(|(name, value)| json!({ "name": name, "value": value }))
                        .collect();
                    params["headers"] = json!(cdp_headers);
                }
                if let Some(pd) = post_data_base64 {
                    params["postData"] = json!(pd);
                }
                let _ = self
                    .conn
                    .call(Some(&target_sid), "Fetch.continueRequest", Some(params))
                    .await;
            }
        }
        Ok(())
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
        self.conn
            .call(
                Some(&self.cdp_session_id),
                "Input.dispatchMouseEvent",
                Some(json!({
                    "type": "mousePressed",
                    "x": sx,
                    "y": sy,
                    "button": "left",
                    "buttons": 1,
                    "clickCount": 1,
                })),
            )
            .await?;

        let total = steps.max(2);
        for i in 1..=total {
            let frac = f64::from(i) / f64::from(total);
            let ix = sx + (tx - sx) * frac;
            let iy = sy + (ty - sy) * frac;
            self.conn
                .call(
                    Some(&self.cdp_session_id),
                    "Input.dispatchMouseEvent",
                    Some(json!({
                        "type": "mouseMoved",
                        "x": ix,
                        "y": iy,
                        "button": "left",
                        "buttons": 1,
                    })),
                )
                .await?;
            tokio::time::sleep(Duration::from_millis(8)).await;
        }

        self.conn
            .call(
                Some(&self.cdp_session_id),
                "Input.dispatchMouseEvent",
                Some(json!({
                    "type": "mouseReleased",
                    "x": tx,
                    "y": ty,
                    "button": "left",
                    "buttons": 0,
                    "clickCount": 1,
                })),
            )
            .await?;
        {
            let mut m = self.mouse.lock().unwrap();
            m.x = tx;
            m.y = ty;
        }
        Ok(())
    }

    async fn set_dialog_interception(&self, enabled: bool) -> Result<(), EngineError> {
        let dismiss_sids: Vec<String> = {
            let mut guard = self.telemetry.lock().await;
            guard.intercept_dialogs = enabled;
            if !enabled {
                guard.dialog_queue.clear();
                guard.pending_dialogs.drain(..).map(|(_, s)| s).collect()
            } else {
                Vec::new()
            }
        };
        for sid in dismiss_sids {
            let _ = self
                .conn
                .call(
                    Some(&sid),
                    "Page.handleJavaScriptDialog",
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
        Ok(poll_telemetry_queue(
            &self.telemetry,
            timeout_ms,
            |g| g.dialog_queue.pop_front(),
            |g| Arc::clone(&g.dialog_notify),
        )
        .await)
    }

    async fn resolve_dialog(
        &self,
        dialog_id: &str,
        accept: bool,
        prompt_text: Option<&str>,
    ) -> Result<(), EngineError> {
        let target_sid = {
            let mut guard = self.telemetry.lock().await;
            guard
                .pending_dialogs
                .iter()
                .position(|(did, _)| did == dialog_id)
                .and_then(|pos| guard.pending_dialogs.remove(pos))
                .map(|(_, sid)| sid)
        };
        let Some(target_sid) = target_sid else {
            return Ok(());
        };
        let mut params = json!({ "accept": accept });
        if let Some(txt) = prompt_text {
            params["promptText"] = json!(txt);
        }
        let _ = self
            .conn
            .call(
                Some(&target_sid),
                "Page.handleJavaScriptDialog",
                Some(params),
            )
            .await;
        Ok(())
    }

    async fn set_file_chooser_interception(&self, enabled: bool) -> Result<(), EngineError> {
        let op_lock = { self.telemetry.lock().await.file_chooser_op_lock.clone() };
        let _op_guard = op_lock.lock().await;
        let oopif_sids = {
            let mut guard = self.telemetry.lock().await;
            guard.intercept_file_chooser = enabled;
            if !enabled {
                guard.file_chooser_queue.clear();
            }
            guard.oopif_sessions.keys().cloned().collect::<Vec<_>>()
        };
        self.conn
            .call(
                Some(&self.cdp_session_id),
                "Page.setInterceptFileChooserDialog",
                Some(json!({ "enabled": enabled })),
            )
            .await?;
        for osid in oopif_sids {
            let _ = self
                .conn
                .call(
                    Some(&osid),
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
        let mut item = poll_telemetry_queue(
            &self.telemetry,
            timeout_ms,
            |g| g.file_chooser_queue.pop_front(),
            |g| Arc::clone(&g.file_chooser_notify),
        )
        .await;
        if let Some(ref mut payload) = item {
            if let (None, Some(bnid)) = (&payload.selector, payload.backend_node_id) {
                let target_sid = self
                    .telemetry
                    .lock()
                    .await
                    .file_choosers
                    .get(&payload.chooser_id)
                    .map(|(sid, _)| sid.clone())
                    .unwrap_or_else(|| self.cdp_session_id.clone());
                payload.selector = self
                    .compute_css_selector_for_backend_node_in_session(&target_sid, bnid)
                    .await;
            }
        }
        Ok(item)
    }

    async fn resolve_file_chooser(
        &self,
        chooser_id: &str,
        files: Vec<PathBuf>,
        payloads: Vec<FileChooserPayloadFile>,
    ) -> Result<(), EngineError> {
        let entry_opt = {
            let guard = self.telemetry.lock().await;
            guard.file_choosers.get(chooser_id).cloned()
        };
        let Some((target_sid, bnid_inner)) = entry_opt else {
            return Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                format!("unknown file chooser '{chooser_id}'"),
                false,
            ));
        };
        let Some(bnid) = bnid_inner else {
            return Err(EngineError::coded(
                ErrorCode::ElementNotFound,
                "file chooser has no target input element",
                false,
            ));
        };

        if !payloads.is_empty() {
            let res = self
                .conn
                .call(
                    Some(&target_sid),
                    "DOM.resolveNode",
                    Some(json!({ "backendNodeId": bnid })),
                )
                .await?;
            let object_id = res["object"]["objectId"]
                .as_str()
                .ok_or_else(|| {
                    EngineError::coded(
                        ErrorCode::ElementNotFound,
                        "file chooser target element is no longer available",
                        false,
                    )
                })?
                .to_string();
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
            let call_res = self
                .conn
                .call(
                    Some(&target_sid),
                    "Runtime.callFunctionOn",
                    Some(json!({
                        "objectId": object_id,
                        "functionDeclaration": fn_src,
                        "arguments": [{ "value": payload_json }],
                        "returnByValue": true,
                    })),
                )
                .await;
            let _ = self
                .conn
                .call(
                    Some(&target_sid),
                    "Runtime.releaseObject",
                    Some(json!({ "objectId": object_id })),
                )
                .await;
            let call_val = call_res?;
            if let Some(exc) = call_val.get("exceptionDetails") {
                let msg = exc["exception"]["description"]
                    .as_str()
                    .or_else(|| exc["text"].as_str())
                    .unwrap_or("failed to set file chooser files");
                return Err(EngineError::coded(
                    ErrorCode::ScriptEvaluationError,
                    msg.to_string(),
                    false,
                ));
            }
            if let Some(err_msg) = call_val["result"]["value"].as_str() {
                return Err(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    err_msg.to_string(),
                    false,
                ));
            }
            return Ok(());
        }

        let paths: Vec<String> = files
            .into_iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        self.conn
            .call(
                Some(&target_sid),
                "DOM.setFileInputFiles",
                Some(json!({
                    "backendNodeId": bnid,
                    "files": paths,
                })),
            )
            .await?;
        Ok(())
    }

    async fn expose_binding(&self, name: &str) -> Result<(), EngineError> {
        let (need_install, oopif_sids) = {
            let guard = self.telemetry.lock().await;
            if guard.exposed_bindings.contains(name) {
                return Err(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    format!("Function \"{name}\" has been already registered"),
                    false,
                ));
            }
            let oopifs: Vec<String> = guard.oopif_sessions.keys().cloned().collect();
            (!guard.cdp_binding_installed, oopifs)
        };
        if need_install {
            self.conn
                .call(
                    Some(&self.cdp_session_id),
                    "Runtime.addBinding",
                    Some(json!({ "name": CDP_INTERNAL_BINDING_NAME })),
                )
                .await?;
        }
        {
            let mut guard = self.telemetry.lock().await;
            if need_install {
                guard.cdp_binding_installed = true;
            }
            guard.exposed_bindings.insert(name.to_string());
        }
        let wrapper_js = cdp_expose_binding_wrapper_js(name);
        self.conn
            .call(
                Some(&self.cdp_session_id),
                "Page.addScriptToEvaluateOnNewDocument",
                Some(json!({ "source": wrapper_js })),
            )
            .await?;
        // Also install immediately on the current document (ignore transient errors if mid-navigation).
        let _ = self
            .conn
            .call(
                Some(&self.cdp_session_id),
                "Runtime.evaluate",
                Some(json!({
                    "expression": wrapper_js,
                    "returnByValue": true,
                })),
            )
            .await;
        // Propagate binding to any already-attached cross-origin iframe (OOPIF) sessions.
        let short = Duration::from_millis(1500);
        for osid in oopif_sids {
            let _ = self
                .conn
                .call_with_timeout(
                    Some(&osid),
                    "Runtime.addBinding",
                    Some(json!({ "name": CDP_INTERNAL_BINDING_NAME })),
                    short,
                )
                .await;
            let _ = self
                .conn
                .call_with_timeout(
                    Some(&osid),
                    "Page.addScriptToEvaluateOnNewDocument",
                    Some(json!({ "source": wrapper_js })),
                    short,
                )
                .await;
            let _ = self
                .conn
                .call_with_timeout(
                    Some(&osid),
                    "Runtime.evaluate",
                    Some(json!({
                        "expression": wrapper_js,
                        "returnByValue": true,
                    })),
                    short,
                )
                .await;
        }
        Ok(())
    }

    async fn poll_exposed_binding(
        &self,
        timeout_ms: u64,
    ) -> Result<Option<ExposedBindingCallPayload>, EngineError> {
        Ok(poll_telemetry_queue(
            &self.telemetry,
            timeout_ms,
            |g| g.binding_queue.pop_front(),
            |g| Arc::clone(&g.binding_notify),
        )
        .await)
    }

    async fn resolve_exposed_binding(
        &self,
        call_id: &str,
        result: Option<serde_json::Value>,
        has_result: bool,
        error: Option<&str>,
        error_stack: Option<&str>,
    ) -> Result<(), EngineError> {
        let entry = {
            let mut guard = self.telemetry.lock().await;
            let removed = guard.pending_bindings.remove(call_id);
            while let Some(front) = guard.pending_binding_order.front() {
                if !guard.pending_bindings.contains_key(front) {
                    guard.pending_binding_order.pop_front();
                } else {
                    break;
                }
            }
            removed
        };
        let Some((caller_sid, exec_ctx_id, page_seq)) = entry else {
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
            "globalThis.__playright_binding_resolve && globalThis.__playright_binding_resolve({page_seq}, {has_result}, {result_json}, {error_json}, {stack_json})"
        );
        let mut params = json!({
            "expression": expr,
            "returnByValue": true,
        });
        if exec_ctx_id > 0 {
            params["contextId"] = json!(exec_ctx_id);
        }
        let _ = self
            .conn
            .call(Some(&caller_sid), "Runtime.evaluate", Some(params))
            .await;
        Ok(())
    }

    async fn bring_to_front(&self) -> Result<(), EngineError> {
        self.conn
            .call(Some(&self.cdp_session_id), "Page.bringToFront", None)
            .await?;
        Ok(())
    }

    async fn list_workers(&self) -> Result<Vec<WorkerTargetInfo>, EngineError> {
        Ok(self.telemetry.lock().await.workers.clone())
    }

    async fn list_service_workers(&self) -> Result<Vec<WorkerTargetInfo>, EngineError> {
        let browser_context_id = { self.telemetry.lock().await.browser_context_id.clone() };
        if browser_context_id.is_empty() {
            return Ok(Vec::new());
        }
        let res = self
            .conn
            .call_with_timeout(None, "Target.getTargets", None, Duration::from_secs(5))
            .await?;
        let mut out = Vec::new();
        let mut live_ids = HashSet::new();
        if let Some(list) = res["targetInfos"].as_array() {
            for info in list {
                if info["type"].as_str() == Some("service_worker")
                    && info["browserContextId"].as_str() == Some(browser_context_id.as_str())
                {
                    if let Some(tid) = info["targetId"].as_str().filter(|s| !s.is_empty()) {
                        live_ids.insert(tid.to_string());
                        out.push(WorkerTargetInfo {
                            worker_id: tid.to_string(),
                            url: info["url"].as_str().unwrap_or_default().to_string(),
                        });
                    }
                }
            }
        }
        self.telemetry
            .lock()
            .await
            .service_worker_sessions
            .retain(|tid, _| live_ids.contains(tid));
        Ok(out)
    }

    async fn eval_in_worker(
        &self,
        worker_id: &str,
        expression: &str,
        await_promise: bool,
    ) -> Result<Value, EngineError> {
        let (is_dedicated, existing_sw_sid, browser_context_id) = {
            let guard = self.telemetry.lock().await;
            let dedicated = guard.workers.iter().any(|w| w.worker_id == worker_id);
            let sw_sid = guard.service_worker_sessions.get(worker_id).cloned();
            (dedicated, sw_sid, guard.browser_context_id.clone())
        };

        let target_sid = if is_dedicated {
            worker_id.to_string()
        } else if let Some(sid) = existing_sw_sid {
            sid
        } else {
            // Check if `worker_id` is a live service_worker target in this context and attach.
            let res = self
                .conn
                .call_with_timeout(None, "Target.getTargets", None, Duration::from_secs(5))
                .await?;
            let is_sw = res["targetInfos"]
                .as_array()
                .is_some_and(|list| {
                    list.iter().any(|info| {
                        info["type"].as_str() == Some("service_worker")
                            && info["targetId"].as_str() == Some(worker_id)
                            && (browser_context_id.is_empty()
                                || info["browserContextId"].as_str()
                                    == Some(browser_context_id.as_str()))
                    })
                });
            if !is_sw {
                return Err(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    format!("worker '{worker_id}' is not attached or has closed"),
                    false,
                ));
            }
            let attach = self
                .conn
                .call_with_timeout(
                    None,
                    "Target.attachToTarget",
                    Some(json!({ "targetId": worker_id, "flatten": true })),
                    Duration::from_secs(5),
                )
                .await?;
            let sw_sid = attach["sessionId"]
                .as_str()
                .ok_or_else(|| {
                    EngineError::Internal("Target.attachToTarget returned no sessionId".into())
                })?
                .to_string();
            self.telemetry
                .lock()
                .await
                .service_worker_sessions
                .insert(worker_id.to_string(), sw_sid.clone());
            sw_sid
        };

        let res = self
            .conn
            .call_with_timeout(
                Some(&target_sid),
                "Runtime.evaluate",
                Some(json!({
                    "expression": expression,
                    "awaitPromise": await_promise,
                    "returnByValue": true,
                })),
                Duration::from_secs(30),
            )
            .await;

        let res = match res {
            Ok(v) => v,
            Err(e) => {
                if !is_dedicated {
                    self.telemetry
                        .lock()
                        .await
                        .service_worker_sessions
                        .remove(worker_id);
                }
                return Err(e);
            }
        };

        if let Some(exc) = res.get("exceptionDetails") {
            let msg = exc["exception"]["description"]
                .as_str()
                .or_else(|| exc["text"].as_str())
                .unwrap_or("JS evaluation error");
            return Err(EngineError::coded(
                ErrorCode::ScriptEvaluationError,
                msg.to_string(),
                false,
            ));
        }

        Ok(res["result"]["value"].clone())
    }

    async fn list_frames(&self) -> Result<Vec<FrameInfo>, EngineError> {
        let short = Duration::from_secs(2);
        if let Ok(tree_res) = self
            .conn
            .call_with_timeout(Some(&self.cdp_session_id), "Page.getFrameTree", None, short)
            .await
        {
            let mut guard = self.telemetry.lock().await;
            merge_cdp_frame_tree(&mut guard, &tree_res["frameTree"], &self.cdp_session_id);
        }
        let oopif_sids: Vec<String> = {
            self.telemetry
                .lock()
                .await
                .oopif_sessions
                .keys()
                .cloned()
                .collect()
        };
        for osid in oopif_sids {
            if let Ok(tree_res) = self
                .conn
                .call_with_timeout(Some(&osid), "Page.getFrameTree", None, short)
                .await
            {
                let mut guard = self.telemetry.lock().await;
                merge_cdp_frame_tree(&mut guard, &tree_res["frameTree"], &osid);
            }
        }
        let guard = self.telemetry.lock().await;
        Ok(guard.snapshot_frames())
    }

    async fn eval_in_frame(
        &self,
        frame_id: &str,
        expression: &str,
        await_promise: bool,
        timeout_ms: Option<u64>,
    ) -> Result<Value, EngineError> {
        let lookup = |guard: &PageTelemetryState| -> Option<(String, Option<i64>, bool)> {
            guard.frame_tree.get(frame_id).map(|f| {
                let is_session_root = f.frame_id == guard.main_frame_id
                    || guard.oopif_sessions.get(&f.cdp_session_id).map(String::as_str)
                        == Some(frame_id);
                (f.cdp_session_id.clone(), f.execution_context_id, is_session_root)
            })
        };

        let mut target = {
            let guard = self.telemetry.lock().await;
            lookup(&guard)
        };
        if target.is_none() {
            let _ = self.list_frames().await;
            let guard = self.telemetry.lock().await;
            target = lookup(&guard);
        }
        let (mut cdp_sid, mut ctx_id, mut is_session_root) = target.ok_or_else(|| {
            EngineError::coded(
                ErrorCode::InvalidRequest,
                format!("frame '{frame_id}' was detached or not found"),
                false,
            )
        })?;

        // For an in-process subframe whose executionContextCreated hasn't arrived yet, wait briefly.
        if ctx_id.is_none() && !is_session_root {
            let wait_deadline = tokio::time::Instant::now() + Duration::from_millis(500);
            while tokio::time::Instant::now() < wait_deadline {
                tokio::time::sleep(Duration::from_millis(25)).await;
                let guard = self.telemetry.lock().await;
                if let Some((sid, cid, root)) = lookup(&guard) {
                    cdp_sid = sid;
                    ctx_id = cid;
                    is_session_root = root;
                    if ctx_id.is_some() || is_session_root {
                        break;
                    }
                } else {
                    break;
                }
            }
        }

        // Last resort for an in-process subframe without a default contextId: create an isolated world.
        if ctx_id.is_none() && !is_session_root {
            if let Ok(world_res) = self
                .conn
                .call_with_timeout(
                    Some(&cdp_sid),
                    "Page.createIsolatedWorld",
                    Some(json!({
                        "frameId": frame_id,
                        "worldName": "playright_frame_eval",
                        "grantUniveralAccess": false,
                    })),
                    Duration::from_secs(2),
                )
                .await
            {
                ctx_id = world_res["executionContextId"].as_i64();
            }
        }

        let mut params = json!({
            "expression": expression,
            "awaitPromise": await_promise,
            "returnByValue": true,
        });
        if let Some(cid) = ctx_id {
            params["contextId"] = json!(cid);
        }

        let timeout = Duration::from_millis(timeout_ms.unwrap_or(30_000));
        let res = self
            .conn
            .call_with_timeout(Some(&cdp_sid), "Runtime.evaluate", Some(params), timeout)
            .await?;

        if let Some(exc) = res.get("exceptionDetails") {
            let msg = exc["exception"]["description"]
                .as_str()
                .or_else(|| exc["text"].as_str())
                .unwrap_or("JS evaluation error");
            return Err(EngineError::coded(
                ErrorCode::ScriptEvaluationError,
                msg.to_string(),
                false,
            ));
        }

        Ok(res["result"]["value"].clone())
    }

    async fn navigate_frame(
        &self,
        frame_id: &str,
        url: &str,
        wait_until: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Result<String, EngineError> {
        let total_ms = timeout_ms.unwrap_or(30_000);
        let started = tokio::time::Instant::now();
        let deadline = started + Duration::from_millis(total_ms);

        let mut frame_meta_opt = {
            self.telemetry
                .lock()
                .await
                .frame_tree
                .get(frame_id)
                .map(|f| (f.cdp_session_id.clone(), f.loader_id.clone(), f.url.clone()))
        };
        if frame_meta_opt.is_none() {
            let _ = self.list_frames().await;
            frame_meta_opt = self
                .telemetry
                .lock()
                .await
                .frame_tree
                .get(frame_id)
                .map(|f| (f.cdp_session_id.clone(), f.loader_id.clone(), f.url.clone()));
        }
        let (cdp_sid, prev_loader_id, prev_url) = frame_meta_opt.ok_or_else(|| {
            EngineError::coded(
                ErrorCode::InvalidRequest,
                format!("frame '{frame_id}' was detached or not found"),
                false,
            )
        })?;

        let nav_res = self
            .conn
            .call_with_timeout(
                Some(&cdp_sid),
                "Page.navigate",
                Some(json!({
                    "url": url,
                    "frameId": frame_id,
                })),
                Duration::from_millis(total_ms),
            )
            .await?;

        if let Some(err_text) = nav_res["errorText"].as_str() {
            if !err_text.is_empty() {
                return Err(EngineError::coded(
                    ErrorCode::NavigationFailed,
                    format!("frame.goto({url}) failed: {err_text}"),
                    false,
                ));
            }
        }

        let target_state = wait_until.unwrap_or("load");
        if target_state != "commit" {
            // Wait for the new document to commit (loaderId or URL change) before polling
            // `document.readyState`, so we do not return early on the outgoing document's "complete".
            let expected_loader = nav_res["loaderId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            if expected_loader.is_some() && expected_loader != prev_loader_id {
                loop {
                    let committed = {
                        let guard = self.telemetry.lock().await;
                        guard.frame_tree.get(frame_id).is_some_and(|f| {
                            f.loader_id == expected_loader
                                || (f.loader_id.is_some() && f.loader_id != prev_loader_id)
                                || (!f.url.is_empty() && f.url != prev_url)
                        })
                    };
                    if committed || tokio::time::Instant::now() >= deadline {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
            let remaining = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .as_millis() as u64;
            self.wait_for_frame_load_state(frame_id, target_state, Some(remaining.max(100)))
                .await?;
        }

        let final_url = self
            .telemetry
            .lock()
            .await
            .frame_tree
            .get(frame_id)
            .map(|f| f.url.clone())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| url.to_string());
        Ok(final_url)
    }

    async fn wait_for_frame_load_state(
        &self,
        frame_id: &str,
        state: &str,
        timeout_ms: Option<u64>,
    ) -> Result<(), EngineError> {
        let state = if state.is_empty() { "load" } else { state };
        if !matches!(state, "load" | "domcontentloaded" | "networkidle" | "commit") {
            return Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                format!("unknown load state '{state}': expected 'load', 'domcontentloaded', or 'networkidle'"),
                false,
            ));
        }
        if state == "commit" {
            return Ok(());
        }
        let total_ms = timeout_ms.unwrap_or(30_000);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(total_ms);
        let mut idle_since: Option<tokio::time::Instant> = None;

        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(EngineError::coded(
                    ErrorCode::NavigationTimeout,
                    format!("frame.waitForLoadState('{state}') timed out after {total_ms}ms"),
                    true,
                ));
            }
            let remaining = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .as_millis() as u64;
            let probe_ms = remaining.clamp(100, 2000);

            if let Ok(Value::String(ready)) = self
                .eval_in_frame(frame_id, "document.readyState", false, Some(probe_ms))
                .await
            {
                let reached = match state {
                    "domcontentloaded" => ready == "interactive" || ready == "complete",
                    "load" => ready == "complete",
                    "networkidle" => {
                        if ready == "complete" {
                            let has_inflight = {
                                let guard = self.telemetry.lock().await;
                                guard.in_flight.values().any(|r| r.frame_id == frame_id)
                            };
                            if has_inflight {
                                idle_since = None;
                                false
                            } else {
                                let since = *idle_since.get_or_insert_with(tokio::time::Instant::now);
                                since.elapsed() >= Duration::from_millis(500)
                            }
                        } else {
                            idle_since = None;
                            false
                        }
                    }
                    _ => true,
                };
                if reached {
                    return Ok(());
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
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
        let (cdp_sid, ctx_id) = self.resolve_handle_frame_context(frame_id).await?;
        let timeout = Duration::from_millis(timeout_ms.unwrap_or(30_000));
        let res = if args.is_empty() {
            let mut params = json!({
                "expression": expression,
                "awaitPromise": await_promise,
                "returnByValue": return_by_value,
            });
            if !return_by_value {
                params["objectGroup"] = json!(PLAYRIGHT_REFS_OBJECT_GROUP);
            }
            if let Some(cid) = ctx_id {
                params["contextId"] = json!(cid);
            }
            self.conn
                .call_with_timeout(Some(&cdp_sid), "Runtime.evaluate", Some(params), timeout)
                .await?
        } else {
            let mut global_params = json!({
                "expression": "globalThis",
                "returnByValue": false,
            });
            if let Some(cid) = ctx_id {
                global_params["contextId"] = json!(cid);
            }
            let global_res = self
                .conn
                .call_with_timeout(
                    Some(&cdp_sid),
                    "Runtime.evaluate",
                    Some(global_params),
                    Duration::from_secs(5),
                )
                .await?;
            let global_oid = global_res["result"]["objectId"]
                .as_str()
                .ok_or_else(|| {
                    EngineError::coded(
                        ErrorCode::ScriptEvaluationError,
                        "failed to resolve globalThis handle for evaluation".to_string(),
                        false,
                    )
                })?
                .to_string();
            let call_args = cdp_args_from_handle_args(args);
            let fn_decl = format!("function(...__pr_args) {{ return ({expression})(...__pr_args); }}");
            let mut call_params = json!({
                "objectId": global_oid,
                "functionDeclaration": fn_decl,
                "arguments": call_args,
                "awaitPromise": await_promise,
                "returnByValue": return_by_value,
            });
            if !return_by_value {
                call_params["objectGroup"] = json!(PLAYRIGHT_REFS_OBJECT_GROUP);
            }
            let call_res = self
                .conn
                .call_with_timeout(
                    Some(&cdp_sid),
                    "Runtime.callFunctionOn",
                    Some(call_params),
                    timeout,
                )
                .await;
            let _ = self
                .conn
                .call(
                    Some(&cdp_sid),
                    "Runtime.releaseObject",
                    Some(json!({ "objectId": global_oid })),
                )
                .await;
            call_res?
        };

        if let Some(exc) = res.get("exceptionDetails") {
            let msg = exc["exception"]["description"]
                .as_str()
                .or_else(|| exc["text"].as_str())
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
            if let Some(u) = res["result"]["unserializableValue"].as_str() {
                out["unserializable_value"] = json!(u);
            }
            return Ok(out);
        }

        let desc = self
            .remote_object_to_descriptor(&res["result"], &cdp_sid, frame_id)
            .await;
        serde_json::to_value(desc)
            .map_err(|e| EngineError::Internal(format!("failed to encode handle descriptor: {e}")))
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
        let (cdp_sid, frame_id) = self.lookup_handle_owner(handle_id).await;
        let timeout = Duration::from_millis(timeout_ms.unwrap_or(30_000));
        let call_args = cdp_args_from_handle_args(args);
        let mut call_params = json!({
            "objectId": handle_id,
            "functionDeclaration": function_declaration,
            "arguments": call_args,
            "awaitPromise": await_promise,
            "returnByValue": return_by_value,
        });
        if !return_by_value {
            call_params["objectGroup"] = json!(PLAYRIGHT_REFS_OBJECT_GROUP);
        }
        let res = self
            .conn
            .call_with_timeout(
                Some(&cdp_sid),
                "Runtime.callFunctionOn",
                Some(call_params),
                timeout,
            )
            .await?;

        if let Some(exc) = res.get("exceptionDetails") {
            let msg = exc["exception"]["description"]
                .as_str()
                .or_else(|| exc["text"].as_str())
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
            if let Some(u) = res["result"]["unserializableValue"].as_str() {
                out["unserializable_value"] = json!(u);
            }
            return Ok(out);
        }

        let desc = self
            .remote_object_to_descriptor(&res["result"], &cdp_sid, frame_id.as_deref())
            .await;
        serde_json::to_value(desc)
            .map_err(|e| EngineError::Internal(format!("failed to encode handle descriptor: {e}")))
    }

    async fn get_handle_properties(
        &self,
        handle_id: &str,
    ) -> Result<Vec<HandlePropertyEntry>, EngineError> {
        let (cdp_sid, frame_id) = self.lookup_handle_owner(handle_id).await;
        let res = self
            .conn
            .call(
                Some(&cdp_sid),
                "Runtime.getProperties",
                Some(json!({
                    "objectId": handle_id,
                    "ownProperties": true,
                })),
            )
            .await?;

        let mut out = Vec::new();
        if let Some(list) = res["result"].as_array() {
            for prop in list {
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
                    .remote_object_to_descriptor(val, &cdp_sid, frame_id.as_deref())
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
        let owner = {
            let mut reg = self.handles.lock().await;
            reg.order.retain(|id| id != handle_id);
            reg.handles.remove(handle_id)
        };
        let cdp_sid = owner
            .map(|o| o.cdp_session_id)
            .unwrap_or_else(|| self.cdp_session_id.clone());
        let _ = self
            .conn
            .call(
                Some(&cdp_sid),
                "Runtime.releaseObject",
                Some(json!({ "objectId": handle_id })),
            )
            .await;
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
            .map_err(|e| EngineError::Internal(format!("failed to decode handle descriptor: {e}")))?;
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
            .map_err(|e| EngineError::Internal(format!("failed to decode array handle: {e}")))?;
        let Some(arr_oid) = arr_desc.handle_id.as_deref() else {
            return Ok(Vec::new());
        };
        let (cdp_sid, owner_frame) = self.lookup_handle_owner(arr_oid).await;
        let props_res = self
            .conn
            .call(
                Some(&cdp_sid),
                "Runtime.getProperties",
                Some(json!({
                    "objectId": arr_oid,
                    "ownProperties": true,
                })),
            )
            .await;
        let _ = self.release_handle(arr_oid).await;
        let props = props_res?;
        let mut indexed: Vec<(usize, RemoteHandleDescriptor)> = Vec::new();
        if let Some(list) = props["result"].as_array() {
            for prop in list {
                let Some(idx) = prop["name"].as_str().and_then(|n| n.parse::<usize>().ok()) else {
                    continue;
                };
                let Some(el_val) = prop.get("value") else {
                    continue;
                };
                let d = self
                    .remote_object_to_descriptor(el_val, &cdp_sid, owner_frame.as_deref())
                    .await;
                if d.handle_id.is_some() && d.is_element {
                    indexed.push((idx, d));
                } else if let Some(oid) = d.handle_id.as_deref() {
                    let _ = self.release_handle(oid).await;
                }
            }
        }
        indexed.sort_by_key(|(idx, _)| *idx);
        Ok(indexed.into_iter().map(|(_, d)| d).collect())
    }
}

impl ChromiumPage {
    async fn register_handle(
        &self,
        object_id: String,
        cdp_session_id: String,
        frame_id: Option<String>,
    ) {
        let evicted = {
            let mut reg = self.handles.lock().await;
            let mut to_evict = None;
            if !reg.handles.contains_key(&object_id) {
                while reg.handles.len() >= MAX_TRACKED_HANDLES {
                    let Some(old_id) = reg.order.pop_front() else {
                        break;
                    };
                    if let Some(old_meta) = reg.handles.remove(&old_id) {
                        to_evict = Some((old_id, old_meta.cdp_session_id));
                        break;
                    }
                }
                reg.order.push_back(object_id.clone());
            }
            reg.handles.insert(
                object_id,
                TrackedCdpHandle {
                    cdp_session_id,
                    frame_id,
                },
            );
            to_evict
        };
        if let Some((old_id, old_sid)) = evicted {
            let _ = self
                .conn
                .call(
                    Some(&old_sid),
                    "Runtime.releaseObject",
                    Some(json!({ "objectId": old_id })),
                )
                .await;
        }
    }

    async fn release_all_handles(&self) {
        let unique_sessions: Vec<String> = {
            let mut reg = self.handles.lock().await;
            if reg.handles.is_empty() {
                return;
            }
            reg.order.clear();
            let set: HashSet<String> = reg
                .handles
                .drain()
                .map(|(_, meta)| meta.cdp_session_id)
                .collect();
            set.into_iter().collect()
        };
        let release_futs = unique_sessions.iter().map(|sid| {
            self.conn.call(
                Some(sid.as_str()),
                "Runtime.releaseObjectGroup",
                Some(json!({ "objectGroup": PLAYRIGHT_REFS_OBJECT_GROUP })),
            )
        });
        let _ = join_all_futs(release_futs).await;
    }

    async fn lookup_handle_owner(&self, handle_id: &str) -> (String, Option<String>) {
        let reg = self.handles.lock().await;
        if let Some(meta) = reg.handles.get(handle_id) {
            (meta.cdp_session_id.clone(), meta.frame_id.clone())
        } else {
            (self.cdp_session_id.clone(), None)
        }
    }

    async fn resolve_handle_frame_context(
        &self,
        frame_id: Option<&str>,
    ) -> Result<(String, Option<i64>), EngineError> {
        let Some(fid) = frame_id.filter(|f| !f.is_empty()) else {
            return Ok((self.cdp_session_id.clone(), None));
        };
        let lookup = |guard: &PageTelemetryState| -> Option<(String, Option<i64>, bool)> {
            guard.frame_tree.get(fid).map(|f| {
                let is_session_root = f.frame_id == guard.main_frame_id
                    || guard.oopif_sessions.get(&f.cdp_session_id).map(String::as_str)
                        == Some(fid);
                (f.cdp_session_id.clone(), f.execution_context_id, is_session_root)
            })
        };
        let mut target = {
            let guard = self.telemetry.lock().await;
            if fid == guard.main_frame_id || fid == "main" {
                return Ok((self.cdp_session_id.clone(), None));
            }
            lookup(&guard)
        };
        if target.is_none() {
            let _ = self.list_frames().await;
            let guard = self.telemetry.lock().await;
            if fid == guard.main_frame_id {
                return Ok((self.cdp_session_id.clone(), None));
            }
            target = lookup(&guard);
        }
        let (cdp_sid, ctx_id, _is_root) = target.ok_or_else(|| {
            EngineError::coded(
                ErrorCode::InvalidRequest,
                format!("frame '{fid}' was detached or not found"),
                false,
            )
        })?;
        Ok((cdp_sid, ctx_id))
    }

    async fn remote_object_to_descriptor(
        &self,
        obj: &Value,
        cdp_session_id: &str,
        frame_id: Option<&str>,
    ) -> RemoteHandleDescriptor {
        let js_type = obj["type"].as_str().unwrap_or("undefined").to_string();
        let subtype = obj["subtype"].as_str().map(String::from);
        let description = obj["description"].as_str();
        let unserializable_value = obj["unserializableValue"].as_str().map(String::from);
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
            self.register_handle(
                oid,
                cdp_session_id.to_string(),
                frame_id.map(String::from),
            )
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
}

fn cdp_args_from_handle_args(args: &[HandleArg]) -> Vec<Value> {
    args.iter()
        .map(|arg| match arg {
            HandleArg::Value { value } => json!({ "value": value }),
            HandleArg::Handle { handle_id } => json!({ "objectId": handle_id }),
            HandleArg::Undefined => json!({}),
        })
        .collect()
}

fn merge_cdp_frame_tree(guard: &mut PageTelemetryState, node: &Value, cdp_session_id: &str) {
    if let Some(frame_obj) = node.get("frame") {
        if let Some(frame_id) = frame_obj["id"].as_str() {
            let parent_id = frame_obj["parentId"].as_str().map(ToString::to_string);
            let name = frame_obj["name"].as_str().unwrap_or("").to_string();
            let base_url = frame_obj["url"].as_str().unwrap_or("");
            let fragment = frame_obj["urlFragment"].as_str().unwrap_or("");
            let full_url = if fragment.is_empty() {
                base_url.to_string()
            } else {
                format!("{base_url}{fragment}")
            };
            guard.frames.insert(frame_id.to_string());
            let owned_by_oopif = guard
                .oopif_sessions
                .iter()
                .find(|(_, root_fid)| root_fid.as_str() == frame_id)
                .map(|(sid, _)| sid.clone());
            let effective_sid = owned_by_oopif.unwrap_or_else(|| cdp_session_id.to_string());
            let loader_id = frame_obj["loaderId"].as_str().map(ToString::to_string);
            if let Some(existing) = guard.frame_tree.get_mut(frame_id) {
                if parent_id.is_some() {
                    existing.parent_frame_id = parent_id;
                }
                if !name.is_empty() || existing.name.is_empty() {
                    existing.name = name;
                }
                if !full_url.is_empty() {
                    existing.url = full_url;
                }
                if loader_id.is_some() {
                    existing.loader_id = loader_id;
                }
                existing.cdp_session_id = effective_sid;
            } else {
                let order = guard.next_frame_order();
                guard.frame_tree.insert(
                    frame_id.to_string(),
                    TrackedFrame {
                        frame_id: frame_id.to_string(),
                        parent_frame_id: parent_id,
                        name,
                        url: full_url,
                        cdp_session_id: effective_sid,
                        execution_context_id: None,
                        loader_id,
                        attached_emitted: true,
                        order,
                    },
                );
            }
        }
    }
    if let Some(children) = node["childFrames"].as_array() {
        for child in children {
            merge_cdp_frame_tree(guard, child, cdp_session_id);
        }
    }
}

pub fn build_hibernation_init_script(snapshots: &[OriginStorageSnapshot]) -> String {
    build_storage_init_script(snapshots)
}

pub fn build_hibernation_restore_dom_js(
    scroll_x: f64,
    scroll_y: f64,
    drafts: &[FormFieldDraft],
) -> String {
    build_restore_drafts_js(scroll_x, scroll_y, drafts)
}

/// `Network.getRequestPostData`, bounded: the body of a request too large to be inlined.
async fn fetch_request_post_data(conn: &CdpConnection, sid: &str, req_id: &str) -> Option<String> {
    match tokio::time::timeout(
        Duration::from_millis(300),
        conn.call(Some(sid), "Network.getRequestPostData", Some(json!({ "requestId": req_id }))),
    )
    .await
    {
        Ok(Ok(v)) => v["postData"].as_str().map(cap_post_data),
        _ => None,
    }
}

type DownloadOwners = HashMap<String, (Arc<Mutex<PageTelemetryState>>, String, String)>;

/// A `Browser.downloadWillBegin` (`begin`) or `Browser.downloadProgress` for its owner page.
/// `false`: nobody owns it yet (a progress is non-final or for a known download otherwise).
async fn route_download_event(
    dispatchers: &TelemetryMap,
    downloads: &mut DownloadOwners,
    begin: bool,
    params: &Value,
) -> bool {
    if begin {
        return route_download_begin(dispatchers, downloads, params).await;
    }
    let guid = params["guid"].as_str().unwrap_or_default();
    let state = params["state"].as_str().unwrap_or_default();
    if state == "inProgress" || guid.is_empty() {
        return true;
    }
    let Some((st, url, name)) = downloads.remove(guid) else {
        return false;
    };
    let guard = st.lock().await;
    let (state, path, error) = if state == "completed" {
        let p = download_dir(&guard.browser_context_id).join(guid);
        ("completed", Some(p.to_string_lossy().to_string()), None)
    } else {
        ("canceled", None, Some("canceled".to_string()))
    };
    let _ = guard.events_tx.send(EngineRawEvent::Telemetry(TelemetryEventKind::Download {
        download_id: guid.to_string(),
        url,
        suggested_filename: name,
        state: state.to_string(),
        path,
        error,
    }));
    true
}

/// Retries the queued download events in arrival order (a begin before its progress); an event
/// still unowned after 10 s is dropped.
async fn retry_unrouted_downloads(
    dispatchers: &TelemetryMap,
    downloads: &mut DownloadOwners,
    queue: &mut VecDeque<(std::time::Instant, bool, Value)>,
) {
    let waiting = std::mem::take(queue);
    for (at, begin, params) in waiting {
        if at.elapsed() > Duration::from_secs(10) {
            continue;
        }
        if !route_download_event(dispatchers, downloads, begin, &params).await {
            queue.push_back((at, begin, params));
        }
    }
}

/// Hands a `Browser.downloadWillBegin` to the page owning its frame (true), or reports that no
/// page does (yet).
async fn route_download_begin(
    dispatchers: &TelemetryMap,
    downloads: &mut DownloadOwners,
    params: &Value,
) -> bool {
    let frame_id = params["frameId"].as_str().unwrap_or_default();
    let guid = params["guid"].as_str().unwrap_or_default().to_string();
    if guid.is_empty() {
        return true;
    }
    let url = params["url"].as_str().unwrap_or_default().to_string();
    let name = params["suggestedFilename"].as_str().unwrap_or("download").to_string();
    let mut owner = None;
    for st in dispatchers.read().await.values() {
        if st.lock().await.frames.contains(frame_id) {
            owner = Some(st.clone());
            break;
        }
    }
    let Some(st) = owner else {
        return false;
    };
    let _ = st.lock().await.events_tx.send(EngineRawEvent::Telemetry(TelemetryEventKind::Download {
        download_id: guid.clone(),
        url: url.clone(),
        suggested_filename: name.clone(),
        state: "started".to_string(),
        path: None,
        error: None,
    }));
    downloads.insert(guid, (st, url, name));
    true
}

const MAX_CONSOLE_ARGS: usize = 64;
const MAX_CONSOLE_ARG_JSON_BYTES: usize = 65_536;
const MAX_CONSOLE_PREVIEW_CHARS: usize = 1024;

fn clip_preview(s: &str) -> String {
    s.chars().take(MAX_CONSOLE_PREVIEW_CHARS).collect()
}

fn parse_cdp_property_preview(prop: &Value) -> Option<Value> {
    match prop["type"].as_str()? {
        "string" => prop["value"].as_str().map(|s| Value::String(s.to_string())),
        "boolean" => match prop["value"].as_str() {
            Some("true") => Some(Value::Bool(true)),
            Some("false") => Some(Value::Bool(false)),
            _ => None,
        },
        "number" => {
            let raw = prop["value"].as_str()?;
            if let Ok(n) = raw.parse::<i64>() {
                Some(Value::Number(n.into()))
            } else if let Ok(f) = raw.parse::<f64>() {
                serde_json::Number::from_f64(f).map(Value::Number)
            } else {
                None
            }
        }
        "object" => {
            if prop["subtype"].as_str() == Some("null") {
                Some(Value::Null)
            } else {
                prop.get("valuePreview").and_then(parse_cdp_preview_value)
            }
        }
        _ => None,
    }
}

fn parse_cdp_preview_value(preview: &Value) -> Option<Value> {
    if preview["overflow"].as_bool().unwrap_or(false) {
        return None;
    }
    let props = preview["properties"].as_array()?;
    match preview["subtype"].as_str() {
        Some("array") => {
            let mut items = Vec::with_capacity(props.len());
            for (idx, prop) in props.iter().enumerate() {
                if prop["name"].as_str().and_then(|n| n.parse::<usize>().ok()) != Some(idx) {
                    return None;
                }
                items.push(parse_cdp_property_preview(prop)?);
            }
            Some(Value::Array(items))
        }
        None => {
            let mut map = serde_json::Map::with_capacity(props.len());
            for prop in props {
                let name = prop["name"].as_str()?.to_string();
                let val = parse_cdp_property_preview(prop)?;
                map.insert(name, val);
            }
            Some(Value::Object(map))
        }
        Some(_) => None,
    }
}

fn extract_cdp_console_location(params: &Value) -> Option<ConsoleLocation> {
    let frame = params["stackTrace"]["callFrames"]
        .as_array()
        .and_then(|frames| frames.first())?;
    Some(ConsoleLocation {
        url: frame["url"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(4096)
            .collect(),
        line_number: frame["lineNumber"].as_u64().unwrap_or(0) as u32,
        column_number: frame["columnNumber"].as_u64().unwrap_or(0) as u32,
    })
}

async fn extract_cdp_console_arg(conn: &CdpConnection, sid: &str, arg: &Value) -> ConsoleArg {
    let arg_type = arg["type"].as_str().unwrap_or("");
    let subtype = arg["subtype"].as_str();
    let preview = arg["value"]
        .as_str()
        .map(clip_preview)
        .or_else(|| arg["description"].as_str().map(clip_preview))
        .or_else(|| arg["unserializableValue"].as_str().map(clip_preview))
        .or_else(|| {
            arg.get("value")
                .filter(|v| !v.is_null() || subtype == Some("null"))
                .map(|v| clip_preview(&v.to_string()))
        })
        .or_else(|| (!arg_type.is_empty()).then(|| clip_preview(arg_type)));

    match arg_type {
        "undefined" => ConsoleArg {
            value: None,
            preview: Some("undefined".to_string()),
            unserializable: false,
        },
        "string" | "boolean" => ConsoleArg {
            value: arg.get("value").cloned(),
            preview,
            unserializable: false,
        },
        "number" => {
            if let Some(unser) = arg["unserializableValue"].as_str() {
                if unser == "-0" {
                    ConsoleArg {
                        value: Some(json!(0)),
                        preview,
                        unserializable: false,
                    }
                } else {
                    ConsoleArg {
                        value: None,
                        preview,
                        unserializable: true,
                    }
                }
            } else {
                ConsoleArg {
                    value: arg.get("value").cloned(),
                    preview,
                    unserializable: false,
                }
            }
        }
        "object" => {
            if subtype == Some("null") {
                return ConsoleArg {
                    value: Some(Value::Null),
                    preview: Some("null".to_string()),
                    unserializable: false,
                };
            }
            if matches!(
                subtype,
                Some(
                    "node"
                        | "proxy"
                        | "promise"
                        | "weakmap"
                        | "weakset"
                        | "iterator"
                        | "generator"
                        | "wasmvalue"
                        | "error"
                )
            ) {
                return ConsoleArg {
                    value: None,
                    preview,
                    unserializable: true,
                };
            }
            if let Some(val) = arg.get("preview").and_then(parse_cdp_preview_value) {
                return ConsoleArg {
                    value: Some(val),
                    preview,
                    unserializable: false,
                };
            }
            if let Some(object_id) = arg["objectId"].as_str() {
                if let Ok(Ok(resp)) = tokio::time::timeout(
                    Duration::from_millis(100),
                    conn.call(
                        Some(sid),
                        "Runtime.callFunctionOn",
                        Some(json!({
                            "objectId": object_id,
                            "functionDeclaration": "function() { return this; }",
                            "returnByValue": true,
                            "silent": true
                        })),
                    ),
                )
                .await
                {
                    if resp["exceptionDetails"].is_null() {
                        if let Some(val) = resp["result"].get("value") {
                            let within_limit = serde_json::to_string(val)
                                .map(|s| s.len() <= MAX_CONSOLE_ARG_JSON_BYTES)
                                .unwrap_or(false);
                            if within_limit {
                                return ConsoleArg {
                                    value: Some(val.clone()),
                                    preview,
                                    unserializable: false,
                                };
                            }
                        }
                    }
                }
            }
            ConsoleArg {
                value: None,
                preview,
                unserializable: true,
            }
        }
        _ => ConsoleArg {
            value: None,
            preview,
            unserializable: true,
        },
    }
}

async fn cdp_browser_event_router(
    mut rx: mpsc::UnboundedReceiver<CdpEvent>,
    dispatchers: TelemetryMap,
    download_retry_notify: Arc<Notify>,
    shutting_down: Arc<AtomicBool>,
) {
    // guid -> (page that started the download, url, suggested filename)
    let mut downloads: DownloadOwners = HashMap::new();
    // Download events (`true`: willBegin, `false`: a terminal progress) whose frame or download
    // no page owns yet, retried when a frame attaches and on a short tick.
    let mut unrouted_downloads: VecDeque<(std::time::Instant, bool, Value)> = VecDeque::new();
    loop {
        if unrouted_downloads.is_empty() {
            let Some(ev) = rx.recv().await else {
                break;
            };
            if shutting_down.load(Ordering::Relaxed) {
                break;
            }
            if matches!(
                ev.method.as_str(),
                "Browser.downloadWillBegin" | "Browser.downloadProgress"
            ) {
                let begin = ev.method == "Browser.downloadWillBegin";
                if !route_download_event(&dispatchers, &mut downloads, begin, &ev.params).await {
                    if unrouted_downloads.len() >= 32 {
                        unrouted_downloads.pop_front();
                    }
                    unrouted_downloads.push_back((
                        std::time::Instant::now(),
                        begin,
                        ev.params,
                    ));
                }
            }
        } else {
            let notified = download_retry_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            tokio::select! {
                maybe_ev = rx.recv() => {
                    let Some(ev) = maybe_ev else {
                        break;
                    };
                    if shutting_down.load(Ordering::Relaxed) {
                        break;
                    }
                    if matches!(
                        ev.method.as_str(),
                        "Browser.downloadWillBegin" | "Browser.downloadProgress"
                    ) {
                        let begin = ev.method == "Browser.downloadWillBegin";
                        if !route_download_event(&dispatchers, &mut downloads, begin, &ev.params).await {
                            if unrouted_downloads.len() >= 32 {
                                unrouted_downloads.pop_front();
                            }
                            unrouted_downloads.push_back((
                                std::time::Instant::now(),
                                begin,
                                ev.params,
                            ));
                        }
                    }
                }
                _ = notified => {
                    retry_unrouted_downloads(&dispatchers, &mut downloads, &mut unrouted_downloads).await;
                }
                _ = tokio::time::sleep(Duration::from_millis(250)) => {
                    retry_unrouted_downloads(&dispatchers, &mut downloads, &mut unrouted_downloads).await;
                }
            }
        }
    }
}

struct OopifInitSnapshot {
    js_enabled: bool,
    exposed_names: Vec<String>,
    active_fetch_params: Option<Value>,
    intercept_file_chooser: bool,
    has_touch: bool,
    ignore_https_errors: bool,
    user_agent: Option<String>,
    worker_ua_override: Option<Value>,
    worker_locale: Option<String>,
    worker_timezone: Option<String>,
    media_params: Option<Value>,
    page_init_scripts: Vec<String>,
    context_init_scripts: Option<Arc<Mutex<Vec<String>>>>,
    context_extra_headers: Option<Arc<Mutex<BTreeMap<String, String>>>>,
    context_offline: Option<Arc<AtomicBool>>,
    context_geolocation: Option<Arc<Mutex<Option<GeolocationSpec>>>>,
    origin_seeds: Option<OriginSeedMap>,
    http_credentials: Option<HttpCredentialsSpec>,
}

async fn initialize_oopif_session(
    conn_f: Arc<CdpConnection>,
    fsid: String,
    waiting: bool,
    snap: OopifInitSnapshot,
) {
    let short = Duration::from_millis(1500);
    let (_, _, _, _, _, _, auto_attach_res) = tokio::join!(
        conn_f.call_with_timeout(Some(&fsid), "Page.enable", None, short),
        conn_f.call_with_timeout(Some(&fsid), "Runtime.enable", None, short),
        conn_f.call_with_timeout(Some(&fsid), "Network.enable", None, short),
        conn_f.call_with_timeout(Some(&fsid), "DOM.enable", None, short),
        conn_f.call_with_timeout(
            Some(&fsid),
            "Page.addScriptToEvaluateOnNewDocument",
            Some(json!({ "source": INIT_BOOTSTRAP_JS })),
            short,
        ),
        conn_f.call_with_timeout(
            Some(&fsid),
            "Emulation.setFocusEmulationEnabled",
            Some(json!({ "enabled": true })),
            short,
        ),
        conn_f.call_with_timeout(
            Some(&fsid),
            "Target.setAutoAttach",
            Some(json!({
                "autoAttach": true,
                "waitForDebuggerOnStart": true,
                "flatten": true,
                "filter": [
                    { "type": "worker", "exclude": false },
                    { "type": "iframe", "exclude": false },
                    { "exclude": true }
                ]
            })),
            short,
        ),
    );
    if auto_attach_res.is_err() {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Target.setAutoAttach",
                Some(json!({
                    "autoAttach": true,
                    "waitForDebuggerOnStart": false,
                    "flatten": true
                })),
                short,
            )
            .await;
    }

    if let Some(ctx_scripts_arc) = snap.context_init_scripts {
        let scripts = ctx_scripts_arc.lock().await.clone();
        for sc in scripts {
            let _ = conn_f
                .call_with_timeout(
                    Some(&fsid),
                    "Page.addScriptToEvaluateOnNewDocument",
                    Some(json!({ "source": sc })),
                    short,
                )
                .await;
        }
    }
    for sc in snap.page_init_scripts {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Page.addScriptToEvaluateOnNewDocument",
                Some(json!({ "source": sc })),
                short,
            )
            .await;
    }
    if let Some(seeds_arc) = snap.origin_seeds {
        let pending_seeds: Vec<(String, String)> = seeds_arc
            .lock()
            .await
            .iter()
            .map(|(origin, entry)| (origin.clone(), entry.script.clone()))
            .collect();
        for (origin, sc) in pending_seeds {
            if let Ok(res) = conn_f
                .call_with_timeout(
                    Some(&fsid),
                    "Page.addScriptToEvaluateOnNewDocument",
                    Some(json!({ "source": sc })),
                    short,
                )
                .await
            {
                if let Some(id) = res["identifier"].as_str() {
                    if let Some(entry) = seeds_arc.lock().await.get_mut(&origin) {
                        entry.registered.push((fsid.clone(), id.to_string()));
                    } else {
                        let _ = conn_f
                            .call_with_timeout(
                                Some(&fsid),
                                "Page.removeScriptToEvaluateOnNewDocument",
                                Some(json!({ "identifier": id })),
                                short,
                            )
                            .await;
                    }
                }
            }
        }
    }

    let raw_headers = match snap.context_extra_headers {
        Some(arc) => arc.lock().await.clone(),
        None => BTreeMap::new(),
    };
    let effective_headers =
        merge_always_auth_headers(&raw_headers, snap.http_credentials.as_ref());
    if !effective_headers.is_empty() {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Network.setExtraHTTPHeaders",
                Some(json!({ "headers": effective_headers })),
                short,
            )
            .await;
    }
    if snap
        .context_offline
        .as_ref()
        .is_some_and(|o| o.load(Ordering::Relaxed))
    {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Network.emulateNetworkConditions",
                Some(json!({
                    "offline": true,
                    "latency": 0,
                    "downloadThroughput": -1,
                    "uploadThroughput": -1,
                })),
                short,
            )
            .await;
    }
    if let Some(geo_arc) = snap.context_geolocation {
        if let Some(geo) = geo_arc.lock().await.clone() {
            let _ = conn_f
                .call_with_timeout(
                    Some(&fsid),
                    "Emulation.setGeolocationOverride",
                    Some(json!({
                        "latitude": geo.latitude,
                        "longitude": geo.longitude,
                        "accuracy": geo.accuracy.unwrap_or(0.0),
                    })),
                    short,
                )
                .await;
        }
    }
    if snap.has_touch {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Emulation.setTouchEmulationEnabled",
                Some(json!({ "enabled": true, "maxTouchPoints": 1 })),
                short,
            )
            .await;
    }
    if let Some(loc) = snap.worker_locale {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Emulation.setLocaleOverride",
                Some(json!({ "locale": loc })),
                short,
            )
            .await;
    }
    if let Some(ua_params) = snap.worker_ua_override {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Emulation.setUserAgentOverride",
                Some(ua_params),
                short,
            )
            .await;
    } else if let Some(ua) = snap.user_agent {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Emulation.setUserAgentOverride",
                Some(json!({ "userAgent": ua })),
                short,
            )
            .await;
    }
    if let Some(tz) = snap.worker_timezone {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Emulation.setTimezoneOverride",
                Some(json!({ "timezoneId": tz })),
                short,
            )
            .await;
    }
    if let Some(media_params) = snap.media_params {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Emulation.setEmulatedMedia",
                Some(media_params),
                short,
            )
            .await;
    }
    if snap.ignore_https_errors {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Security.setIgnoreCertificateErrors",
                Some(json!({ "ignore": true })),
                short,
            )
            .await;
    }
    if !snap.js_enabled {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Emulation.setScriptExecutionDisabled",
                Some(json!({ "value": true })),
                short,
            )
            .await;
    }
    if snap.intercept_file_chooser {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Page.setInterceptFileChooserDialog",
                Some(json!({ "enabled": true })),
                short,
            )
            .await;
    }
    if let Some(fetch_params) = snap.active_fetch_params {
        let _ = conn_f
            .call_with_timeout(Some(&fsid), "Fetch.enable", Some(fetch_params), short)
            .await;
    }
    if !snap.exposed_names.is_empty() {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Runtime.addBinding",
                Some(json!({ "name": CDP_INTERNAL_BINDING_NAME })),
                short,
            )
            .await;
        for bname in &snap.exposed_names {
            let wrapper_js = cdp_expose_binding_wrapper_js(bname);
            let _ = conn_f
                .call_with_timeout(
                    Some(&fsid),
                    "Page.addScriptToEvaluateOnNewDocument",
                    Some(json!({ "source": wrapper_js })),
                    short,
                )
                .await;
            let _ = conn_f
                .call_with_timeout(
                    Some(&fsid),
                    "Runtime.evaluate",
                    Some(json!({
                        "expression": wrapper_js,
                        "returnByValue": true,
                    })),
                    short,
                )
                .await;
        }
    }
    if waiting {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Runtime.runIfWaitingForDebugger",
                None,
                short,
            )
            .await;
    }
}

fn spawn_cdp_session_event_router(
    sid: String,
    rx: mpsc::UnboundedReceiver<CdpEvent>,
    conn: Arc<CdpConnection>,
    state_arc: Arc<Mutex<PageTelemetryState>>,
    dispatchers: TelemetryMap,
    download_retry_notify: Arc<Notify>,
    shutting_down: Arc<AtomicBool>,
) {
    let fut: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
        Box::pin(cdp_session_event_router(
            sid,
            rx,
            conn,
            state_arc,
            dispatchers,
            download_retry_notify,
            shutting_down,
        ));
    tokio::spawn(fut);
}

async fn cdp_session_event_router(
    sid: String,
    mut rx: mpsc::UnboundedReceiver<CdpEvent>,
    conn: Arc<CdpConnection>,
    state_arc: Arc<Mutex<PageTelemetryState>>,
    dispatchers: TelemetryMap,
    download_retry_notify: Arc<Notify>,
    shutting_down: Arc<AtomicBool>,
) {
    while let Some(ev) = rx.recv().await {
        if shutting_down.load(Ordering::Relaxed) {
            break;
        }
        if ev.session_id.as_deref() != Some(sid.as_str()) {
            if ev.method == "Target.detachedFromTarget"
                && ev.params["sessionId"].as_str() == Some(sid.as_str())
            {
                break;
            }
            continue;
        }

        match ev.method.as_str() {
            "Page.frameNavigated" => {
                if let (Some(frame), Some(loader)) =
                    (ev.params["frame"]["id"].as_str(), ev.params["frame"]["loaderId"].as_str())
                {
                    let mut guard = state_arc.lock().await;
                    let main_frame = ev.params["frame"]["parentId"].is_null()
                        && (guard.main_cdp_session_id.is_empty()
                            || sid == guard.main_cdp_session_id);
                    guard.forget_requests_of_gone_documents(frame, Some(loader), main_frame);
                }
            }
            "Page.frameDetached" if ev.params["reason"].as_str() == Some("remove") => {
                if let Some(frame) = ev.params["frameId"].as_str() {
                    state_arc.lock().await.forget_requests_of_gone_documents(frame, None, false);
                }
            }
            _ => {}
        }
        match ev.method.as_str() {
            "Network.requestWillBeSent" => {
                let req_id = ev.params["requestId"].as_str().unwrap_or_default().to_string();
                let url = ev.params["request"]["url"].as_str().unwrap_or_default().to_string();
                let method = ev.params["request"]["method"].as_str().unwrap_or("GET").to_string();
                let resource_type = ev.params["type"].as_str().unwrap_or("Other").to_string();
                let mut request_headers = cap_headers(&ev.params["request"]["headers"]);
                let post_data = ev.params["request"]["postData"].as_str().map(cap_post_data);
                let has_post_data = post_data.is_some() || ev.params["request"]["hasPostData"].as_bool().unwrap_or(false);
                let frame_id = ev.params["frameId"].as_str().unwrap_or_default().to_string();
                let loader_id = ev.params["loaderId"].as_str().unwrap_or_default().to_string();
                if !req_id.is_empty() {
                    let mut guard = state_arc.lock().await;
                    if let Some(extra) = guard.early_request_headers.remove(&req_id) {
                        request_headers.extend(extra);
                    }
                    let rewritten_url =
                        guard.take_early_rewrite(&req_id, !ev.params["redirectResponse"].is_null());
                    let emit_url = rewritten_url.as_ref().unwrap_or(&url).clone();
                    let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                        TelemetryEventKind::RequestStarted {
                            method: method.clone(),
                            url: emit_url,
                            request_id: Some(req_id.clone()),
                            resource_type: Some(resource_type.to_ascii_lowercase()),
                            detail: NetworkDetail {
                                request_headers: request_headers.clone(),
                                post_data: post_data.clone(),
                                ..NetworkDetail::default()
                            },
                        },
                    ));
                    // A redirect re-uses the request id: the new hop replaces the old one.
                    guard.in_flight.insert(
                        req_id,
                        TrackedRequest {
                            method,
                            url,
                            resource_type,
                            failed_status: None,
                            request_headers,
                            post_data,
                            has_post_data,
                            frame_id,
                            loader_id,
                            rewritten_url,
                        },
                    );
                }
            }
            "Network.requestWillBeSentExtraInfo" => {
                // The headers actually sent: cookies, extra headers and `route.continue` edits.
                let req_id = ev.params["requestId"].as_str().unwrap_or_default().to_string();
                if req_id.is_empty() {
                    continue;
                }
                let headers = cap_headers(&ev.params["headers"]);
                let mut guard = state_arc.lock().await;
                if let Some(req) = guard.in_flight.get_mut(&req_id) {
                    req.request_headers.extend(headers);
                } else {
                    guard.stash_early_headers(req_id, headers);
                }
            }
            "Network.responseReceived" => {
                let req_id = ev.params["requestId"].as_str().unwrap_or_default().to_string();
                let status = ev.params["response"]["status"].as_u64().unwrap_or(0) as u16;
                let response_headers = cap_headers(&ev.params["response"]["headers"]);
                let status_text = ev.params["response"]["statusText"].as_str().map(ToString::to_string);
                // A body too large to be inlined in `requestWillBeSent` is fetched on demand,
                // off the router loop (it would otherwise stall every other event for up to the
                // timeout): errors fetch it when they finish, the others in a task.
                let mut guard = state_arc.lock().await;
                let (method, request_headers, post_data, has_post_data, rewritten_url) = match guard.in_flight.get(&req_id) {
                    Some(r) => (r.method.clone(), r.request_headers.clone(), r.post_data.clone(), r.has_post_data, r.rewritten_url.clone()),
                    None => ("GET".to_string(), BTreeMap::new(), None, false, None),
                };
                let url = rewritten_url
                    .unwrap_or_else(|| ev.params["response"]["url"].as_str().unwrap_or_default().to_string());
                // Only a request that carries a body (not a GET/OPTIONS ...) has one to fetch.
                let needs_post_data = post_data.is_none() && has_post_data;
                let detail = NetworkDetail {
                    request_headers,
                    response_headers,
                    status_text,
                    post_data,
                    frame_origin: None,
                };
                if status >= 400 {
                    if let Some(req) = guard.in_flight.get_mut(&req_id) {
                        req.failed_status = Some(status);
                    }
                    guard
                        .pending_error_bodies
                        .insert(req_id, (method, url, status, detail));
                } else if needs_post_data {
                    drop(guard);
                    let (conn_clone, sid_clone, state_clone) = (conn.clone(), sid.clone(), state_arc.clone());
                    tokio::spawn(async move {
                        let mut detail = detail;
                        detail.post_data = fetch_request_post_data(&conn_clone, &sid_clone, &req_id).await;
                        let guard = state_clone.lock().await;
                        let _ = guard.events_tx.send(EngineRawEvent::Telemetry(TelemetryEventKind::HttpRequest {
                            method,
                            url,
                            status,
                            request_id: (!req_id.is_empty()).then_some(req_id),
                            detail,
                        }));
                    });
                } else {
                    let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                        TelemetryEventKind::HttpRequest {
                            method,
                            url,
                            status,
                            request_id: (!req_id.is_empty()).then_some(req_id),
                            detail,
                        },
                    ));
                }
            }
            "Network.loadingFinished" => {
                let req_id = ev.params["requestId"].as_str().unwrap_or_default().to_string();
                let fetch_post;
                let maybe_err = {
                    let mut guard = state_arc.lock().await;
                    let err_info = guard.pending_error_bodies.remove(&req_id);
                    fetch_post = err_info.is_some()
                        && guard.in_flight.get(&req_id).is_some_and(|r| r.has_post_data);
                    guard.early_request_headers.remove(&req_id);
                    guard.early_rewrites.remove(&req_id);
                    guard.attempted_auth_requests.remove(&req_id);
                    if err_info.is_none() {
                        guard.in_flight.remove(&req_id);
                    }
                    err_info
                };
                if let Some((method, url, status, mut detail)) = maybe_err {
                    let conn_clone = conn.clone();
                    let sid_clone = sid.clone();
                    let state_clone = state_arc.clone();
                    tokio::spawn(async move {
                        if detail.post_data.is_none() && fetch_post {
                            detail.post_data = fetch_request_post_data(&conn_clone, &sid_clone, &req_id).await;
                        }
                        let body_preview = match tokio::time::timeout(
                            Duration::from_millis(500),
                            conn_clone.call(
                                Some(&sid_clone),
                                "Network.getResponseBody",
                                Some(json!({ "requestId": req_id })),
                            ),
                        )
                        .await
                        {
                            Ok(Ok(v)) => {
                                if v["base64Encoded"].as_bool().unwrap_or(false) {
                                    v["body"].as_str().and_then(|s| {
                                        base64::engine::general_purpose::STANDARD
                                            .decode(s)
                                            .ok()
                                            .map(|raw| {
                                                String::from_utf8_lossy(&raw)
                                                    .chars()
                                                    .take(512)
                                                    .collect::<String>()
                                            })
                                    })
                                } else {
                                    v["body"]
                                        .as_str()
                                        .map(|s| s.chars().take(512).collect::<String>())
                                }
                            }
                            _ => None,
                        };
                        let mut guard = state_clone.lock().await;
                        let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                            TelemetryEventKind::HttpFailure {
                                method,
                                url,
                                status,
                                body_preview,
                                request_id: Some(req_id.clone()),
                                detail,
                            },
                        ));
                        guard.in_flight.remove(&req_id);
                    });
                }
            }
            "Network.loadingFailed" => {
                let req_id = ev.params["requestId"].as_str().unwrap_or_default().to_string();
                let error_text = ev.params["errorText"]
                    .as_str()
                    .unwrap_or("net::ERR_FAILED")
                    .to_string();
                let mut guard = state_arc.lock().await;
                let removed = guard.in_flight.remove(&req_id);
                guard.early_request_headers.remove(&req_id);
                guard.early_rewrites.remove(&req_id);
                guard.attempted_auth_requests.remove(&req_id);
                let maybe_err = guard.pending_error_bodies.remove(&req_id);
                if let Some((method, url, status, detail)) = maybe_err {
                    let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                        TelemetryEventKind::HttpFailure {
                            method,
                            url,
                            status,
                            body_preview: None,
                            request_id: None,
                            detail,
                        },
                    ));
                } else if let Some(req) = removed {
                    if !ev.params["canceled"].as_bool().unwrap_or(false) {
                        let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                            TelemetryEventKind::RequestFailed {
                                method: req.method,
                                url: req.rewritten_url.unwrap_or(req.url),
                                error_text,
                                request_id: (!req_id.is_empty()).then_some(req_id),
                                detail: NetworkDetail {
                                    request_headers: req.request_headers,
                                    post_data: req.post_data,
                                    ..NetworkDetail::default()
                                },
                            },
                        ));
                    }
                }
            }
            "Runtime.consoleAPICalled" => {
                let level = ev.params["type"].as_str().unwrap_or("log").to_string();
                let raw_args = ev.params["args"].as_array();
                let args_txt = raw_args
                    .map(|arr| {
                        arr.iter()
                            .map(|a| {
                                a["value"]
                                    .as_str()
                                    .map(ToString::to_string)
                                    .unwrap_or_else(|| {
                                        a["description"]
                                            .as_str()
                                            .map(ToString::to_string)
                                            .unwrap_or_else(|| a["value"].to_string())
                                    })
                            })
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default();
                let frame_origin = {
                    let guard = state_arc.lock().await;
                    if !guard.main_cdp_session_id.is_empty() && sid != guard.main_cdp_session_id {
                        guard
                            .oopif_sessions
                            .get(&sid)
                            .and_then(|fid| guard.frame_tree.get(fid))
                            .and_then(|f| extract_url_origin(&f.url))
                    } else {
                        None
                    }
                };
                let location = extract_cdp_console_location(&ev.params);
                let raw_vec: Vec<Value> = raw_args
                    .map(|arr| arr.iter().take(MAX_CONSOLE_ARGS).cloned().collect())
                    .unwrap_or_default();
                let needs_async = raw_vec
                    .iter()
                    .any(|a| a["type"].as_str() == Some("object") && a["objectId"].as_str().is_some());
                if needs_async {
                    let conn_c = Arc::clone(&conn);
                    let sid_c = sid.clone();
                    let state_c = Arc::clone(&state_arc);
                    tokio::spawn(async move {
                        let budget = tokio::time::Instant::now() + Duration::from_millis(250);
                        let mut args = Vec::with_capacity(raw_vec.len());
                        for a in &raw_vec {
                            let rem = budget.saturating_duration_since(tokio::time::Instant::now());
                            if rem.is_zero() {
                                args.push(ConsoleArg {
                                    value: None,
                                    preview: a["description"]
                                        .as_str()
                                        .or_else(|| a["type"].as_str())
                                        .map(clip_preview),
                                    unserializable: true,
                                });
                            } else {
                                let extracted = tokio::time::timeout(
                                    rem,
                                    extract_cdp_console_arg(&conn_c, &sid_c, a),
                                )
                                .await
                                .unwrap_or_else(|_| ConsoleArg {
                                    value: None,
                                    preview: a["description"]
                                        .as_str()
                                        .or_else(|| a["type"].as_str())
                                        .map(clip_preview),
                                    unserializable: true,
                                });
                                args.push(extracted);
                            }
                        }
                        let kind = match level.as_str() {
                            "error" => TelemetryEventKind::ConsoleError {
                                message: args_txt,
                                frame_origin,
                                args,
                                location,
                            },
                            "warning" => TelemetryEventKind::ConsoleWarn {
                                message: args_txt,
                                frame_origin,
                                args,
                                location,
                            },
                            _ => TelemetryEventKind::ConsoleInfo {
                                level,
                                message: args_txt,
                                frame_origin,
                                args,
                                location,
                            },
                        };
                        let _ = state_c
                            .lock()
                            .await
                            .events_tx
                            .send(EngineRawEvent::Telemetry(kind));
                    });
                } else {
                    let mut args = Vec::with_capacity(raw_vec.len());
                    for a in &raw_vec {
                        args.push(extract_cdp_console_arg(&conn, &sid, a).await);
                    }
                    let kind = match level.as_str() {
                        "error" => TelemetryEventKind::ConsoleError {
                            message: args_txt,
                            frame_origin,
                            args,
                            location,
                        },
                        "warning" => TelemetryEventKind::ConsoleWarn {
                            message: args_txt,
                            frame_origin,
                            args,
                            location,
                        },
                        _ => TelemetryEventKind::ConsoleInfo {
                            level,
                            message: args_txt,
                            frame_origin,
                            args,
                            location,
                        },
                    };
                    let _ = state_arc
                        .lock()
                        .await
                        .events_tx
                        .send(EngineRawEvent::Telemetry(kind));
                }
            }
            "Runtime.exceptionThrown" => {
                let desc = ev.params["exceptionDetails"]["exception"]["description"]
                    .as_str()
                    .or_else(|| ev.params["exceptionDetails"]["text"].as_str())
                    .unwrap_or("Uncaught exception")
                    .chars()
                    .take(4096)
                    .collect::<String>();
                let _ = state_arc.lock().await.events_tx.send(EngineRawEvent::Telemetry(
                    TelemetryEventKind::UncaughtError { message: desc, frame_origin: None },
                ));
            }
            "Page.javascriptDialogOpening" => {
                let dialog_type = ev.params["type"].as_str().unwrap_or("alert").to_string();
                let accept = matches!(dialog_type.as_str(), "alert" | "beforeunload");
                let message = ev.params["message"].as_str().unwrap_or_default().to_string();
                let default_prompt = ev.params["defaultPrompt"].as_str().map(ToString::to_string);
                let intercepted = {
                    let mut guard = state_arc.lock().await;
                    let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                        TelemetryEventKind::Dialog {
                            dialog_type: dialog_type.clone(),
                            message: message.clone(),
                        },
                    ));
                    if guard.intercept_dialogs {
                        let did = format!("cdp-dlg-{}", guard.next_dialog_id);
                        guard.next_dialog_id += 1;
                        guard.pending_dialogs.push_back((did.clone(), sid.clone()));
                        guard.dialog_queue.push_back(InterceptedDialogPayload {
                            dialog_id: did,
                            dialog_type,
                            message,
                            default_value: default_prompt,
                        });
                        guard.dialog_notify.notify_one();
                        true
                    } else {
                        false
                    }
                };
                if !intercepted {
                    let conn_clone = conn.clone();
                    let sid_clone = sid.clone();
                    tokio::spawn(async move {
                        let _ = conn_clone
                            .call(
                                Some(&sid_clone),
                                "Page.handleJavaScriptDialog",
                                Some(json!({ "accept": accept })),
                            )
                            .await;
                    });
                }
            }
            "Page.javascriptDialogClosed" => {
                let mut guard = state_arc.lock().await;
                if let Some(pos) = guard.pending_dialogs.iter().position(|(_, s)| s == &sid) {
                    guard.pending_dialogs.remove(pos);
                }
            }
            "Page.fileChooserOpened" => {
                let mode = ev.params["mode"].as_str().unwrap_or("selectSingle");
                let is_multiple = mode == "selectMultiple";
                let backend_node_id = ev.params["backendNodeId"].as_i64();
                let mut guard = state_arc.lock().await;
                if guard.intercept_file_chooser {
                    let cid = format!("cdp-fc-{}", guard.next_file_chooser_id);
                    guard.next_file_chooser_id += 1;
                    while guard.file_choosers.len() >= 64 {
                        match guard.file_chooser_order.pop_front() {
                            Some(oldest) => {
                                guard.file_choosers.remove(&oldest);
                            }
                            None => break,
                        }
                    }
                    guard.file_chooser_order.push_back(cid.clone());
                    guard
                        .file_choosers
                        .insert(cid.clone(), (sid.clone(), backend_node_id));
                    guard.file_chooser_queue.push_back(InterceptedFileChooserPayload {
                        chooser_id: cid,
                        is_multiple,
                        backend_node_id,
                        selector: None,
                    });
                    guard.file_chooser_notify.notify_one();
                }
            }
            "Runtime.bindingCalled"
                if ev.params["name"].as_str() == Some(CDP_INTERNAL_BINDING_NAME) =>
            {
                if let Some(payload_str) = ev.params["payload"].as_str() {
                    if let Ok(parsed) = serde_json::from_str::<Value>(payload_str) {
                        let binding_name =
                            parsed["name"].as_str().unwrap_or_default().to_string();
                        let page_seq = parsed["seq"].as_u64().unwrap_or(0);
                        let exec_ctx_id =
                            ev.params["executionContextId"].as_i64().unwrap_or(0);
                        let args = parsed["args"].as_array().cloned().unwrap_or_default();
                        let is_main_frame = parsed["isMainFrame"].as_bool().unwrap_or(true);
                        let frame_url = parsed["frameUrl"].as_str().map(ToString::to_string);
                        let frame_name = parsed["frameName"].as_str().map(ToString::to_string);
                        let mut guard = state_arc.lock().await;
                        if guard.exposed_bindings.contains(&binding_name) {
                            let cid = format!("cdp-bind-{}", guard.next_binding_call_id);
                            guard.next_binding_call_id += 1;
                            while let Some(front) = guard.pending_binding_order.front() {
                                if !guard.pending_bindings.contains_key(front) {
                                    guard.pending_binding_order.pop_front();
                                } else {
                                    break;
                                }
                            }
                            while guard.pending_bindings.len() >= 1024 {
                                match guard.pending_binding_order.pop_front() {
                                    Some(oldest) => {
                                        guard.pending_bindings.remove(&oldest);
                                    }
                                    None => break,
                                }
                            }
                            if guard.pending_binding_order.len() > 2048 {
                                let live: HashSet<String> =
                                    guard.pending_bindings.keys().cloned().collect();
                                guard.pending_binding_order.retain(|k| live.contains(k));
                            }
                            guard.pending_binding_order.push_back(cid.clone());
                            guard
                                .pending_bindings
                                .insert(cid.clone(), (sid.clone(), exec_ctx_id, page_seq));
                            guard.binding_queue.push_back(ExposedBindingCallPayload {
                                call_id: cid,
                                name: binding_name,
                                args,
                                is_main_frame,
                                frame_url,
                                frame_name,
                            });
                            guard.binding_notify.notify_one();
                        }
                    }
                }
            }
            "Target.attachedToTarget"
                if ev.params["targetInfo"]["type"].as_str() == Some("worker") =>
            {
                if let Some(worker_sid) = ev.params["sessionId"].as_str() {
                    let url = ev.params["targetInfo"]["url"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    let waiting = ev.params["waitingForDebugger"].as_bool().unwrap_or(false);
                    let (ua_ov, loc_ov, tz_ov) = {
                        let mut guard = state_arc.lock().await;
                        if !guard.workers.iter().any(|w| w.worker_id == worker_sid) {
                            guard.workers.push(WorkerTargetInfo {
                                worker_id: worker_sid.to_string(),
                                url,
                            });
                        }
                        (
                            guard.worker_ua_override.clone(),
                            guard.worker_locale.clone(),
                            guard.worker_timezone.clone(),
                        )
                    };
                    if waiting || ua_ov.is_some() || loc_ov.is_some() || tz_ov.is_some() {
                        let conn_w = Arc::clone(&conn);
                        let wsid = worker_sid.to_string();
                        tokio::spawn(async move {
                            let short = Duration::from_millis(1500);
                            if let Some(loc) = loc_ov {
                                let _ = conn_w
                                    .call_with_timeout(
                                        Some(&wsid),
                                        "Emulation.setLocaleOverride",
                                        Some(json!({ "locale": loc })),
                                        short,
                                    )
                                    .await;
                            }
                            if let Some(ua) = ua_ov {
                                let _ = conn_w
                                    .call_with_timeout(
                                        Some(&wsid),
                                        "Emulation.setUserAgentOverride",
                                        Some(ua),
                                        short,
                                    )
                                    .await;
                            }
                            if let Some(tz) = tz_ov {
                                let _ = conn_w
                                    .call_with_timeout(
                                        Some(&wsid),
                                        "Emulation.setTimezoneOverride",
                                        Some(json!({ "timezoneId": tz })),
                                        short,
                                    )
                                    .await;
                            }
                            if waiting {
                                let _ = conn_w
                                    .call_with_timeout(
                                        Some(&wsid),
                                        "Runtime.runIfWaitingForDebugger",
                                        None,
                                        short,
                                    )
                                    .await;
                            }
                        });
                    }
                }
            }
            "Target.attachedToTarget"
                if ev.params["targetInfo"]["type"].as_str() == Some("iframe") =>
            {
                if let (Some(iframe_sid), Some(target_id)) = (
                    ev.params["sessionId"].as_str(),
                    ev.params["targetInfo"]["targetId"].as_str(),
                ) {
                    let url = ev.params["targetInfo"]["url"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    let waiting = ev.params["waitingForDebugger"].as_bool().unwrap_or(false);
                    dispatchers
                        .write()
                        .await
                        .insert(iframe_sid.to_string(), Arc::clone(&state_arc));
                    // Subscribe in the per-session demux *before* enabling domains or resuming
                    // `waitingForDebugger` (draining any early events pre-buffered by `transport`).
                    let iframe_rx = conn.subscribe_session(iframe_sid);
                    spawn_cdp_session_event_router(
                        iframe_sid.to_string(),
                        iframe_rx,
                        Arc::clone(&conn),
                        Arc::clone(&state_arc),
                        dispatchers.clone(),
                        Arc::clone(&download_retry_notify),
                        Arc::clone(&shutting_down),
                    );
                    let init_snap = {
                        let mut guard = state_arc.lock().await;
                        guard
                            .oopif_sessions
                            .insert(iframe_sid.to_string(), target_id.to_string());
                        guard.frames.insert(target_id.to_string());
                        if let Some(existing) = guard.frame_tree.get_mut(target_id) {
                            existing.cdp_session_id = iframe_sid.to_string();
                            existing.execution_context_id = None;
                            if !url.is_empty() {
                                existing.url = url;
                            }
                        } else {
                            let order = guard.next_frame_order();
                            let parent_id = if guard.main_frame_id.is_empty() {
                                None
                            } else {
                                Some(guard.main_frame_id.clone())
                            };
                            guard.frame_tree.insert(
                                target_id.to_string(),
                                TrackedFrame {
                                    frame_id: target_id.to_string(),
                                    parent_frame_id: parent_id.clone(),
                                    name: String::new(),
                                    url: url.clone(),
                                    cdp_session_id: iframe_sid.to_string(),
                                    execution_context_id: None,
                                    loader_id: None,
                                    attached_emitted: true,
                                    order,
                                },
                            );
                            let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                                TelemetryEventKind::FrameAttached {
                                    frame_id: target_id.to_string(),
                                    parent_frame_id: parent_id,
                                    name: String::new(),
                                    url,
                                },
                            ));
                        }
                        OopifInitSnapshot {
                            js_enabled: guard.javascript_enabled,
                            exposed_names: guard.exposed_bindings.iter().cloned().collect(),
                            active_fetch_params: guard.active_fetch_params.clone(),
                            intercept_file_chooser: guard.intercept_file_chooser,
                            has_touch: guard.has_touch,
                            ignore_https_errors: guard.ignore_https_errors,
                            user_agent: guard.user_agent.clone(),
                            worker_ua_override: guard.worker_ua_override.clone(),
                            worker_locale: guard.worker_locale.clone(),
                            worker_timezone: guard.worker_timezone.clone(),
                            media_params: guard
                                .media_emulation
                                .is_active()
                                .then(|| guard.media_emulation.cdp_params()),
                            page_init_scripts: guard.page_init_scripts.clone(),
                            context_init_scripts: guard.context_init_scripts.clone(),
                            context_extra_headers: guard.context_extra_headers.clone(),
                            context_offline: guard.context_offline.clone(),
                            context_geolocation: guard.context_geolocation.clone(),
                            origin_seeds: guard.origin_seeds.clone(),
                            http_credentials: guard.http_credentials.clone(),
                        }
                    };
                    download_retry_notify.notify_one();
                    tokio::spawn(initialize_oopif_session(
                        Arc::clone(&conn),
                        iframe_sid.to_string(),
                        waiting,
                        init_snap,
                    ));
                }
            }
            "Target.detachedFromTarget" => {
                if let Some(detached_sid) = ev.params["sessionId"].as_str() {
                    let was_oopif = {
                        let mut guard = state_arc.lock().await;
                        guard.workers.retain(|w| w.worker_id != detached_sid);
                        guard.pending_dialogs.retain(|(_, s)| s != detached_sid);
                        guard.intercept_sessions.retain(|_, s| s != detached_sid);
                        guard.oopif_sessions.remove(detached_sid).is_some()
                    };
                    if was_oopif {
                        dispatchers.write().await.remove(detached_sid);
                    }
                    conn.remove_session(detached_sid);
                }
            }
            "Runtime.executionContextCreated" => {
                let ctx = &ev.params["context"];
                let is_default = ctx["auxData"]["isDefault"].as_bool().unwrap_or(false);
                if is_default {
                    if let (Some(ctx_id), Some(frame_id)) =
                        (ctx["id"].as_i64(), ctx["auxData"]["frameId"].as_str())
                    {
                        let mut guard = state_arc.lock().await;
                        if let Some(f) = guard.frame_tree.get_mut(frame_id) {
                            f.execution_context_id = Some(ctx_id);
                            f.cdp_session_id = sid.clone();
                        }
                    }
                }
            }
            "Runtime.executionContextDestroyed" => {
                if let Some(ctx_id) = ev.params["executionContextId"].as_i64() {
                    let mut guard = state_arc.lock().await;
                    for f in guard.frame_tree.values_mut() {
                        if f.cdp_session_id == sid && f.execution_context_id == Some(ctx_id) {
                            f.execution_context_id = None;
                        }
                    }
                }
            }
            "Runtime.executionContextsCleared" => {
                let mut guard = state_arc.lock().await;
                for f in guard.frame_tree.values_mut() {
                    if f.cdp_session_id == sid {
                        f.execution_context_id = None;
                    }
                }
            }
            "Page.frameAttached" => {
                if let Some(id) = ev.params["frameId"].as_str() {
                    let parent_id = ev.params["parentFrameId"].as_str().map(ToString::to_string);
                    let mut guard = state_arc.lock().await;
                    guard.frames.insert(id.to_string());
                    if let Some(existing) = guard.frame_tree.get_mut(id) {
                        if parent_id.is_some() {
                            existing.parent_frame_id = parent_id.clone();
                        }
                        if !existing.attached_emitted {
                            existing.attached_emitted = true;
                            let emit_parent = existing.parent_frame_id.clone();
                            let emit_name = existing.name.clone();
                            let emit_url = existing.url.clone();
                            let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                                TelemetryEventKind::FrameAttached {
                                    frame_id: id.to_string(),
                                    parent_frame_id: emit_parent,
                                    name: emit_name,
                                    url: emit_url,
                                },
                            ));
                        }
                    } else {
                        let order = guard.next_frame_order();
                        guard.frame_tree.insert(
                            id.to_string(),
                            TrackedFrame {
                                frame_id: id.to_string(),
                                parent_frame_id: parent_id.clone(),
                                name: String::new(),
                                url: String::new(),
                                cdp_session_id: sid.clone(),
                                execution_context_id: None,
                                loader_id: None,
                                attached_emitted: true,
                                order,
                            },
                        );
                        let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                            TelemetryEventKind::FrameAttached {
                                frame_id: id.to_string(),
                                parent_frame_id: parent_id,
                                name: String::new(),
                                url: String::new(),
                            },
                        ));
                    }
                }
                download_retry_notify.notify_one();
            }
            // A swap (cross-process navigation) keeps the frame: only a removal prunes it.
            "Page.frameDetached" if ev.params["reason"].as_str() == Some("remove") => {
                if let Some(id) = ev.params["frameId"].as_str() {
                    let mut guard = state_arc.lock().await;
                    let removed = guard.remove_frame_subtree(id);
                    for fid in removed {
                        let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                            TelemetryEventKind::FrameDetached { frame_id: fid },
                        ));
                    }
                }
            }
            "Page.frameNavigated" => {
                // The requests of the documents this one replaced were forgotten above
                // (`forget_requests_of_gone_documents`).
                let frame_obj = &ev.params["frame"];
                if let (Some(frame_id), Some(base_url)) =
                    (frame_obj["id"].as_str(), frame_obj["url"].as_str())
                {
                    let fragment = frame_obj["urlFragment"].as_str().unwrap_or("");
                    let full_url = if fragment.is_empty() {
                        base_url.to_string()
                    } else {
                        format!("{base_url}{fragment}")
                    };
                    let parent_id_raw = frame_obj["parentId"].as_str().map(ToString::to_string);
                    let name = frame_obj["name"].as_str().unwrap_or("").to_string();
                    let loader_id = frame_obj["loaderId"].as_str().map(ToString::to_string);

                    let (is_main, seeds_arc_opt) = {
                        let mut guard = state_arc.lock().await;
                        let is_main = parent_id_raw.is_none()
                            && (guard.main_cdp_session_id.is_empty()
                                || sid == guard.main_cdp_session_id);
                        guard.frames.insert(frame_id.to_string());
                        let effective_parent = if let Some(existing) = guard.frame_tree.get_mut(frame_id) {
                            if is_main {
                                existing.parent_frame_id = None;
                            } else if parent_id_raw.is_some() {
                                existing.parent_frame_id = parent_id_raw.clone();
                            }
                            existing.name = name.clone();
                            existing.url = full_url.clone();
                            if loader_id.is_some() {
                                existing.loader_id = loader_id;
                            }
                            existing.cdp_session_id = sid.clone();
                            existing.parent_frame_id.clone()
                        } else {
                            let order = guard.next_frame_order();
                            guard.frame_tree.insert(
                                frame_id.to_string(),
                                TrackedFrame {
                                    frame_id: frame_id.to_string(),
                                    parent_frame_id: parent_id_raw.clone(),
                                    name: name.clone(),
                                    url: full_url.clone(),
                                    cdp_session_id: sid.clone(),
                                    execution_context_id: None,
                                    loader_id,
                                    attached_emitted: true,
                                    order,
                                },
                            );
                            parent_id_raw.clone()
                        };
                        let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                            TelemetryEventKind::FrameNavigated {
                                frame_id: frame_id.to_string(),
                                parent_frame_id: effective_parent,
                                name,
                                url: full_url.clone(),
                            },
                        ));
                        if is_main {
                            let s = guard.origin_seeds.clone();
                            let _ = guard.events_tx.send(EngineRawEvent::FrameNavigated {
                                url: full_url.clone(),
                            });
                            (true, s)
                        } else {
                            (false, None)
                        }
                    };
                    if is_main {
                        let origin_opt = extract_url_origin(&full_url);
                        if let (Some(seeds_arc), Some(origin)) = (seeds_arc_opt, origin_opt) {
                            if let Some(entry) = seeds_arc.lock().await.remove(&origin) {
                                let conn_clone = conn.clone();
                                tokio::spawn(async move {
                                    for (target_sid, script_id) in entry.registered {
                                        let _ = conn_clone
                                            .call(
                                                Some(&target_sid),
                                                "Page.removeScriptToEvaluateOnNewDocument",
                                                Some(json!({ "identifier": script_id })),
                                            )
                                            .await;
                                    }
                                });
                            }
                        }
                    }
                }
            }
            "Page.navigatedWithinDocument" => {
                if let (Some(frame_id), Some(url)) =
                    (ev.params["frameId"].as_str(), ev.params["url"].as_str())
                {
                    let mut guard = state_arc.lock().await;
                    let (parent_id, name) = if let Some(existing) = guard.frame_tree.get_mut(frame_id) {
                        existing.url = url.to_string();
                        (existing.parent_frame_id.clone(), existing.name.clone())
                    } else {
                        (None, String::new())
                    };
                    let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                        TelemetryEventKind::FrameNavigated {
                            frame_id: frame_id.to_string(),
                            parent_frame_id: parent_id,
                            name,
                            url: url.to_string(),
                        },
                    ));
                }
            }
            "Target.targetCrashed" => {
                let reason = ev.params["status"].as_str().unwrap_or("crashed").to_string();
                let _ = state_arc
                    .lock()
                    .await
                    .events_tx
                    .send(EngineRawEvent::TargetCrashed { reason });
            }
            "Fetch.requestPaused" => {
                let intercept_id = ev.params["requestId"].as_str().unwrap_or_default().to_string();
                let url = ev.params["request"]["url"].as_str().unwrap_or_default().to_string();
                let method = ev.params["request"]["method"].as_str().unwrap_or("GET").to_string();
                let resource_type = ev.params["resourceType"].as_str().unwrap_or("Other").to_string();
                let post_data = ev.params["request"]["postData"].as_str().map(ToString::to_string);
                let mut headers = BTreeMap::new();
                if let Some(obj) = ev.params["request"]["headers"].as_object() {
                    for (k, v) in obj {
                        if let Some(vs) = v.as_str() {
                            headers.insert(k.clone(), vs.to_string());
                        }
                    }
                }
                if !intercept_id.is_empty() {
                    let mut guard = state_arc.lock().await;
                    let mut injected_auth = false;
                    if let Some(ref creds) = guard.http_credentials {
                        if creds.send.as_deref() == Some("always")
                            && creds
                                .origin
                                .as_deref()
                                .is_none_or(|o| origins_match(o, &url))
                            && !headers.keys().any(|k| k.eq_ignore_ascii_case("authorization"))
                        {
                            headers.insert(
                                "Authorization".to_string(),
                                basic_auth_header(&creds.username, &creds.password),
                            );
                            injected_auth = true;
                        }
                    }
                    // Internal pause for origin-scoped `httpCredentials: { send: 'always' }`
                    // when no user route handlers are active.
                    if !guard.has_user_routes {
                        drop(guard);
                        let mut params = json!({ "requestId": intercept_id });
                        if injected_auth {
                            let cdp_headers: Vec<Value> = headers
                                .into_iter()
                                .map(|(name, value)| json!({ "name": name, "value": value }))
                                .collect();
                            params["headers"] = json!(cdp_headers);
                        }
                        let conn_clone = Arc::clone(&conn);
                        let sid_clone = sid.clone();
                        tokio::spawn(async move {
                            let _ = conn_clone
                                .call(
                                    Some(&sid_clone),
                                    "Fetch.continueRequest",
                                    Some(params),
                                )
                                .await;
                        });
                    } else {
                        if injected_auth {
                            guard
                                .pending_auth_intercept_headers
                                .insert(intercept_id.clone(), headers.clone());
                        }
                        let frame_origin = if !guard.main_cdp_session_id.is_empty()
                            && sid != guard.main_cdp_session_id
                        {
                            guard
                                .oopif_sessions
                                .get(&sid)
                                .and_then(|fid| guard.frame_tree.get(fid))
                                .and_then(|f| extract_url_origin(&f.url))
                        } else {
                            None
                        };
                        let payload = InterceptedRequestPayload {
                            intercept_id,
                            url,
                            method,
                            resource_type,
                            headers,
                            post_data,
                            frame_origin,
                        };
                        guard
                            .intercept_sessions
                            .insert(payload.intercept_id.clone(), sid.clone());
                        if let Some(network_id) = ev.params["networkId"].as_str() {
                            guard
                                .intercept_network_ids
                                .insert(payload.intercept_id.clone(), network_id.to_string());
                        }
                        guard.intercept_queue.push_back(payload);
                        guard.intercept_notify.notify_one();
                    }
                }
            }
            "Fetch.authRequired" => {
                let request_id = ev.params["requestId"].as_str().unwrap_or_default().to_string();
                if !request_id.is_empty() {
                    let challenge_origin = ev.params["authChallenge"]["origin"]
                        .as_str()
                        .unwrap_or_default();
                    let response = {
                        let mut guard = state_arc.lock().await;
                        let st = &mut *guard;
                        let creds_match = st.http_credentials.as_ref().and_then(|creds| {
                            let origin_ok = match creds.origin.as_deref() {
                                None => true,
                                Some(expected) => origins_match(expected, challenge_origin),
                            };
                            if !origin_ok || st.attempted_auth_requests.contains(&request_id) {
                                return None;
                            }
                            while st.attempted_auth_requests.len() >= EARLY_HEADERS_MAX {
                                match st.attempted_auth_order.pop_front() {
                                    Some(old) => {
                                        st.attempted_auth_requests.remove(&old);
                                    }
                                    None => break,
                                }
                            }
                            st.attempted_auth_requests.insert(request_id.clone());
                            st.attempted_auth_order.push_back(request_id.clone());
                            if st.attempted_auth_order.len() > EARLY_HEADERS_MAX * 4 {
                                let live = &st.attempted_auth_requests;
                                st.attempted_auth_order.retain(|k| live.contains(k));
                            }
                            Some((creds.username.clone(), creds.password.clone()))
                        });
                        match creds_match {
                            Some((username, password)) => json!({
                                "response": "ProvideCredentials",
                                "username": username,
                                "password": password,
                            }),
                            None => json!({ "response": "CancelAuth" }),
                        }
                    };
                    let conn_clone = Arc::clone(&conn);
                    let sid_clone = sid.clone();
                    tokio::spawn(async move {
                        let _ = conn_clone
                            .call(
                                Some(&sid_clone),
                                "Fetch.continueWithAuth",
                                Some(json!({
                                    "requestId": request_id,
                                    "authChallengeResponse": response,
                                })),
                            )
                            .await;
                    });
                }
            }
            _ => {}
        }
    }
}

#[cfg(target_os = "macos")]
fn mac_editing_commands(modifiers: u32, code: &str) -> &'static [&'static str] {
    // CDP modifier bits: Alt = 1, Control = 2, Meta = 4, Shift = 8.
    const ALT: u32 = 1;
    const CTRL: u32 = 2;
    const META: u32 = 4;
    const SHIFT: u32 = 8;

    let normalized_buf;
    let norm_code = if code.len() == 1 {
        let ch = code.as_bytes()[0];
        if ch.is_ascii_alphabetic() {
            normalized_buf = format!("Key{}", (ch as char).to_ascii_uppercase());
            normalized_buf.as_str()
        } else {
            code
        }
    } else {
        code
    };

    match (modifiers, norm_code) {
        (0, "Backspace") => &["deleteBackward"],
        (0, "Delete") => &["deleteForward"],
        (0, "ArrowLeft") => &["moveLeft"],
        (SHIFT, "ArrowLeft") => &["moveLeftAndModifySelection"],
        (0, "ArrowRight") => &["moveRight"],
        (SHIFT, "ArrowRight") => &["moveRightAndModifySelection"],
        (0, "ArrowUp") => &["moveUp"],
        (SHIFT, "ArrowUp") => &["moveUpAndModifySelection"],
        (0, "ArrowDown") => &["moveDown"],
        (SHIFT, "ArrowDown") => &["moveDownAndModifySelection"],
        (META, "ArrowLeft") => &["moveToLeftEndOfLine"],
        (m, "ArrowLeft") if m == META | SHIFT => &["moveToLeftEndOfLineAndModifySelection"],
        (META, "ArrowRight") => &["moveToRightEndOfLine"],
        (m, "ArrowRight") if m == META | SHIFT => &["moveToRightEndOfLineAndModifySelection"],
        (META, "ArrowUp") => &["moveToBeginningOfDocument"],
        (m, "ArrowUp") if m == META | SHIFT => &["moveToBeginningOfDocumentAndModifySelection"],
        (META, "ArrowDown") => &["moveToEndOfDocument"],
        (m, "ArrowDown") if m == META | SHIFT => &["moveToEndOfDocumentAndModifySelection"],
        (META, "Backspace") => &["deleteToBeginningOfLine"],
        (ALT, "ArrowLeft") => &["moveWordLeft"],
        (m, "ArrowLeft") if m == ALT | SHIFT => &["moveWordLeftAndModifySelection"],
        (ALT, "ArrowRight") => &["moveWordRight"],
        (m, "ArrowRight") if m == ALT | SHIFT => &["moveWordRightAndModifySelection"],
        (ALT, "ArrowUp") => &["moveBackward", "moveToBeginningOfParagraph"],
        (m, "ArrowUp") if m == ALT | SHIFT => &["moveParagraphBackwardAndModifySelection"],
        (ALT, "ArrowDown") => &["moveForward", "moveToEndOfParagraph"],
        (m, "ArrowDown") if m == ALT | SHIFT => &["moveParagraphForwardAndModifySelection"],
        (ALT, "Backspace") => &["deleteWordBackward"],
        (ALT, "Delete") => &["deleteWordForward"],
        (CTRL, "KeyA") => &["moveToBeginningOfParagraph"],
        (m, "KeyA") if m == CTRL | SHIFT => &["moveToBeginningOfParagraphAndModifySelection"],
        (CTRL, "KeyE") => &["moveToEndOfParagraph"],
        (m, "KeyE") if m == CTRL | SHIFT => &["moveToEndOfParagraphAndModifySelection"],
        (CTRL, "KeyB") => &["moveBackward"],
        (m, "KeyB") if m == CTRL | SHIFT => &["moveBackwardAndModifySelection"],
        (CTRL, "KeyF") => &["moveForward"],
        (m, "KeyF") if m == CTRL | SHIFT => &["moveForwardAndModifySelection"],
        (CTRL, "KeyN") => &["moveDown"],
        (m, "KeyN") if m == CTRL | SHIFT => &["moveDownAndModifySelection"],
        (CTRL, "KeyP") => &["moveUp"],
        (m, "KeyP") if m == CTRL | SHIFT => &["moveUpAndModifySelection"],
        (CTRL, "KeyD") => &["deleteForward"],
        (CTRL, "KeyH") => &["deleteBackward"],
        (CTRL, "KeyK") => &["deleteToEndOfParagraph"],
        (CTRL, "KeyT") => &["transpose"],
        (CTRL, "KeyO") => &["insertNewlineIgnoringFieldEditor"],
        (CTRL, "KeyV") => &["pageDown"],
        (CTRL, "KeyY") => &["yank"],
        (META, "KeyA") => &["selectAll"],
        (META, "KeyC") => &["copy"],
        (META, "KeyV") => &["paste"],
        (META, "KeyX") => &["cut"],
        (META, "KeyZ") => &["undo"],
        (m, "KeyZ") if m == META | SHIFT => &["redo"],
        (0, "Home") => &["scrollToBeginningOfDocument"],
        (SHIFT, "Home") => &["moveToBeginningOfDocumentAndModifySelection"],
        (0, "End") => &["scrollToEndOfDocument"],
        (SHIFT, "End") => &["moveToEndOfDocumentAndModifySelection"],
        _ => &[],
    }
}

fn modifier_bit_for_token(token: &str) -> u32 {
    playright_engine::modifier_bit_for_token(token)
}

fn map_key_descriptor(token: &str) -> (String, String, u32, Option<String>) {
    match token {
        "Shift" | "ShiftLeft" => ("Shift".into(), "ShiftLeft".into(), 16, None),
        "ShiftRight" => ("Shift".into(), "ShiftRight".into(), 16, None),
        "Control" | "ControlLeft" => ("Control".into(), "ControlLeft".into(), 17, None),
        "ControlRight" => ("Control".into(), "ControlRight".into(), 17, None),
        "Alt" | "AltLeft" => ("Alt".into(), "AltLeft".into(), 18, None),
        "AltRight" => ("Alt".into(), "AltRight".into(), 18, None),
        "Meta" | "MetaLeft" => ("Meta".into(), "MetaLeft".into(), 91, None),
        "MetaRight" => ("Meta".into(), "MetaRight".into(), 93, None),
        "ControlOrMeta" => {
            if cfg!(target_os = "macos") {
                ("Meta".into(), "MetaLeft".into(), 91, None)
            } else {
                ("Control".into(), "ControlLeft".into(), 17, None)
            }
        }
        "Enter" => ("Enter".into(), "Enter".into(), 13, Some("\r".into())),
        "Tab" => ("Tab".into(), "Tab".into(), 9, None),
        "Escape" | "Esc" => ("Escape".into(), "Escape".into(), 27, None),
        "Backspace" => ("Backspace".into(), "Backspace".into(), 8, None),
        "Delete" => ("Delete".into(), "Delete".into(), 46, None),
        "Space" | " " => (" ".into(), "Space".into(), 32, Some(" ".into())),
        "ArrowUp" => ("ArrowUp".into(), "ArrowUp".into(), 38, None),
        "ArrowDown" => ("ArrowDown".into(), "ArrowDown".into(), 40, None),
        "ArrowLeft" => ("ArrowLeft".into(), "ArrowLeft".into(), 37, None),
        "ArrowRight" => ("ArrowRight".into(), "ArrowRight".into(), 39, None),
        "Home" => ("Home".into(), "Home".into(), 36, None),
        "End" => ("End".into(), "End".into(), 35, None),
        "PageUp" => ("PageUp".into(), "PageUp".into(), 33, None),
        "PageDown" => ("PageDown".into(), "PageDown".into(), 34, None),
        // Blink opens the keyboard context menu on VK_APPS, or VK_F10 with Shift.
        "ContextMenu" => ("ContextMenu".into(), "ContextMenu".into(), 93, None),
        other => {
            if let Some(vk) = function_key_vk(other) {
                return (other.to_string(), other.to_string(), vk, None);
            }
            if other.chars().count() == 1 {
                let ch = other.chars().next().unwrap();
                let (code, vk) = us_layout_char_code_vk(ch);
                (other.to_string(), code, vk, Some(other.to_string()))
            } else {
                (other.to_string(), other.to_string(), 0, None)
            }
        }
    }
}

/// Maps a single US-layout character to its DOM `KeyboardEvent.code` and Windows Virtual Key code.
/// Unmapped characters return `("", 0)` so callers omit `code`/`windowsVirtualKeyCode` instead of
/// sending colliding ASCII codepoints (e.g. `.` = 46 = `VK_DELETE`) (#197).
fn us_layout_char_code_vk(ch: char) -> (String, u32) {
    if ch.is_ascii_alphabetic() {
        let up = ch.to_ascii_uppercase();
        return (format!("Key{up}"), up as u32);
    }
    if ch.is_ascii_digit() {
        return (format!("Digit{ch}"), ch as u32);
    }
    let mapped = match ch {
        '!' => ("Digit1", 49),
        '@' => ("Digit2", 50),
        '#' => ("Digit3", 51),
        '$' => ("Digit4", 52),
        '%' => ("Digit5", 53),
        '^' => ("Digit6", 54),
        '&' => ("Digit7", 55),
        '*' => ("Digit8", 56),
        '(' => ("Digit9", 57),
        ')' => ("Digit0", 48),
        '-' | '_' => ("Minus", 189),
        '=' | '+' => ("Equal", 187),
        '[' | '{' => ("BracketLeft", 219),
        ']' | '}' => ("BracketRight", 221),
        '\\' | '|' => ("Backslash", 220),
        ';' | ':' => ("Semicolon", 186),
        '\'' | '"' => ("Quote", 222),
        '`' | '~' => ("Backquote", 192),
        ',' | '<' => ("Comma", 188),
        '.' | '>' => ("Period", 190),
        '/' | '?' => ("Slash", 191),
        _ => return (String::new(), 0),
    };
    (mapped.0.to_string(), mapped.1)
}

/// The virtual key code of `F1`…`F24` (VK_F1 = 112), as in Playwright's US layout.
fn function_key_vk(token: &str) -> Option<u32> {
    let digits = token.strip_prefix('F').filter(|d| !d.starts_with('0'))?;
    match digits.parse::<u32>() {
        Ok(n @ 1..=24) => Some(111 + n),
        _ => None,
    }
}

fn png_ihdr_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let h = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    Some((w.max(1), h.max(1)))
}

/// Reads the page's current client hints in the shape `Emulation.setUserAgentOverride` takes.
const UA_METADATA_JS: &str = r#"(async () => {
  const d = navigator.userAgentData;
  if (!d || !d.getHighEntropyValues) return null;
  const h = await d.getHighEntropyValues(['architecture', 'bitness', 'model', 'platformVersion', 'fullVersionList', 'wow64']);
  return {
    brands: d.brands || [],
    fullVersionList: h.fullVersionList || [],
    platform: d.platform || '',
    platformVersion: h.platformVersion || '',
    architecture: h.architecture || '',
    model: h.model || '',
    mobile: !!d.mobile,
    bitness: h.bitness || '',
    wow64: !!h.wow64,
  };
})()"#;

fn parse_three_part_version(raw: &str) -> Option<String> {
    let mut nums = [0u32; 3];
    let mut count = 0usize;
    for part in raw.trim().split(['.', '_', '-']) {
        if count == 3 {
            break;
        }
        let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            break;
        }
        nums[count] = digits.parse().ok()?;
        count += 1;
    }
    if count == 0 {
        return None;
    }
    Some(format!("{}.{}.{}", nums[0], nums[1], nums[2]))
}

fn host_os_version() -> Option<&'static str> {
    static HOST_VER: OnceLock<Option<String>> = OnceLock::new();
    HOST_VER
        .get_or_init(|| {
            #[cfg(target_os = "macos")]
            {
                let mut buf = [0u8; 64];
                let mut len = buf.len();
                let rc = unsafe {
                    libc::sysctlbyname(
                        c"kern.osproductversion".as_ptr(),
                        buf.as_mut_ptr().cast(),
                        &mut len,
                        std::ptr::null_mut(),
                        0,
                    )
                };
                if rc == 0 && len > 0 {
                    let end = buf[..len].iter().position(|&b| b == 0).unwrap_or(len);
                    if let Ok(s) = std::str::from_utf8(&buf[..end]) {
                        if let Some(v) = parse_three_part_version(s) {
                            return Some(v);
                        }
                    }
                }
                None
            }
            #[cfg(target_os = "linux")]
            {
                let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
                if unsafe { libc::uname(&mut uts) } == 0 {
                    let cstr = unsafe { std::ffi::CStr::from_ptr(uts.release.as_ptr()) };
                    if let Ok(s) = cstr.to_str() {
                        if let Some(v) = parse_three_part_version(s) {
                            return Some(v);
                        }
                    }
                }
                None
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            {
                None
            }
        })
        .as_deref()
}

fn derive_vendor_brand(
    user_agent: &str,
    product_name: &str,
    binary_path: Option<&Path>,
) -> Option<&'static str> {
    let bin_lc = binary_path
        .map(|p| p.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let is_headless_shell =
        bin_lc.contains("headless-shell") || bin_lc.contains("headless_shell");
    if !is_headless_shell
        && (bin_lc.contains("chrome for testing") || bin_lc.contains("chrome-for-testing"))
    {
        Some("Google Chrome for Testing")
    } else if !is_headless_shell
        && (bin_lc.contains("google chrome")
            || bin_lc.contains("google-chrome")
            || bin_lc.contains("google/chrome")
            || bin_lc.contains("google\\chrome"))
    {
        Some("Google Chrome")
    } else if user_agent.contains("Edg/")
        || bin_lc.contains("msedge")
        || bin_lc.contains("microsoft edge")
    {
        Some("Microsoft Edge")
    } else if bin_lc.contains("brave") {
        Some("Brave")
    } else if is_headless_shell
        || (bin_lc.is_empty()
            && (product_name.eq_ignore_ascii_case("HeadlessChrome")
                || user_agent.contains("HeadlessChrome/")))
    {
        Some("HeadlessChrome")
    } else {
        None
    }
}

fn derive_platform_version(user_agent: &str, platform: &str, host_ver: Option<&str>) -> String {
    match platform {
        "macOS" => {
            let ua_ver = user_agent
                .split_once("Mac OS X ")
                .and_then(|(_, tail)| {
                    let tok: String = tail
                        .chars()
                        .take_while(|c| c.is_ascii_digit() || *c == '_' || *c == '.')
                        .collect();
                    parse_three_part_version(&tok)
                });
            // Chromium's reduced UA string freezes macOS at 10_15_7 while `userAgentData`
            // exposes the real macOS release from the host system.
            match (ua_ver.as_deref(), host_ver) {
                (None | Some("10.15.7"), Some(hv)) if cfg!(target_os = "macos") => hv.to_string(),
                (Some(uv), _) => uv.to_string(),
                (None, _) => String::new(),
            }
        }
        "Windows" => {
            if let Some((_, tail)) = user_agent.split_once("Windows NT ") {
                let tok: String = tail
                    .chars()
                    .take_while(|c| c.is_ascii_digit() || *c == '.')
                    .collect();
                match tok.as_str() {
                    "6.3" => return "0.3.0".to_string(),
                    "6.2" => return "0.2.0".to_string(),
                    "6.1" => return "0.1.0".to_string(),
                    _ => {
                        if let Some(v) = parse_three_part_version(&tok) {
                            return v;
                        }
                    }
                }
            }
            if cfg!(target_os = "windows") {
                host_ver.unwrap_or("").to_string()
            } else {
                String::new()
            }
        }
        "Android" => user_agent
            .split_once("Android ")
            .and_then(|(_, tail)| parse_three_part_version(tail))
            .unwrap_or_default(),
        "Chrome OS" => user_agent
            .split_once("CrOS ")
            .and_then(|(_, tail)| tail.split_whitespace().nth(1))
            .and_then(parse_three_part_version)
            .unwrap_or_default(),
        "Linux" => {
            if cfg!(target_os = "linux") {
                host_ver.unwrap_or("").to_string()
            } else {
                // A host version only describes the host's own OS.
                String::new()
            }
        }
        _ => String::new(),
    }
}

/// Client hints rebuilt from the user agent string, browser product (`Chrome/158.0.7000.1` or
/// `HeadlessChrome/158.0.7000.1`), launched binary path, and host OS version, for when the page
/// is still on `about:blank` (not a secure context).
fn derive_ua_metadata(
    user_agent: &str,
    product: &str,
    binary_path: Option<&Path>,
    host_ver: Option<&str>,
) -> Option<Value> {
    let (prod_name, full) = product.split_once('/').filter(|(_, v)| !v.is_empty())?;
    let major = full.split('.').next().unwrap_or(full);
    let platform = if user_agent.contains("Android") {
        "Android"
    } else if user_agent.contains("Mac OS X") || user_agent.contains("Macintosh") {
        "macOS"
    } else if user_agent.contains("Windows") {
        "Windows"
    } else if user_agent.contains("CrOS") {
        "Chrome OS"
    } else {
        "Linux"
    };
    let mobile = user_agent.contains("Mobile") || (platform == "Android" && user_agent.contains("wv"));
    let architecture = if mobile && platform == "Android" {
        ""
    } else if user_agent.contains("aarch64") || user_agent.contains("arm64") {
        "arm"
    } else if user_agent.contains("x86_64") || user_agent.contains("Win64") || user_agent.contains("WOW64") {
        if platform == "macOS" && cfg!(target_arch = "aarch64") {
            "arm"
        } else {
            "x86"
        }
    } else if cfg!(target_arch = "aarch64") {
        "arm"
    } else {
        "x86"
    };
    let platform_version = derive_platform_version(user_agent, platform, host_ver);
    let vendor_brand = derive_vendor_brand(user_agent, prod_name, binary_path);

    let mut brands = vec![json!({ "brand": "Chromium", "version": major })];
    let mut full_version_list = vec![json!({ "brand": "Chromium", "version": full })];
    if let Some(vendor) = vendor_brand {
        brands.push(json!({ "brand": vendor, "version": major }));
        full_version_list.push(json!({ "brand": vendor, "version": full }));
    }
    brands.push(json!({ "brand": "Not.A/Brand", "version": "24" }));
    full_version_list.push(json!({ "brand": "Not.A/Brand", "version": "24.0.0.0" }));

    Some(json!({
        "brands": brands,
        "fullVersionList": full_version_list,
        "platform": platform,
        "platformVersion": platform_version,
        "architecture": architecture,
        "model": "",
        "mobile": mobile,
        "bitness": if mobile && platform == "Android" { "" } else { "64" },
        "wow64": user_agent.contains("WOW64"),
    }))
}

fn ua_override_params(user_agent: &str, locale: &str, metadata: Option<Value>) -> Value {
    let mut params = json!({ "userAgent": user_agent, "acceptLanguage": locale });
    if let Some(meta) = metadata {
        params["userAgentMetadata"] = meta;
    }
    params
}

fn parse_pdf_length_inches(raw: &str, name: &str, allow_zero: bool) -> Result<f64, EngineError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            format!("Failed to parse {name} value: empty string"),
            false,
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    let (num_str, divisor) = if let Some(v) = lower.strip_suffix("px") {
        (v.trim(), 96.0)
    } else if let Some(v) = lower.strip_suffix("in") {
        (v.trim(), 1.0)
    } else if let Some(v) = lower.strip_suffix("cm") {
        (v.trim(), 2.54)
    } else if let Some(v) = lower.strip_suffix("mm") {
        (v.trim(), 25.4)
    } else {
        (trimmed, 96.0)
    };
    let val: f64 = num_str.parse().map_err(|_| {
        EngineError::coded(
            ErrorCode::InvalidRequest,
            format!("Failed to parse {name} value: {raw}"),
            false,
        )
    })?;
    if !val.is_finite() || val < 0.0 || (!allow_zero && val == 0.0) {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            format!("Invalid {name} value: {raw}"),
            false,
        ));
    }
    Ok(val / divisor)
}

fn paper_format_inches(format: &str) -> Option<(f64, f64)> {
    match format.to_ascii_lowercase().as_str() {
        "letter" => Some((8.5, 11.0)),
        "legal" => Some((8.5, 14.0)),
        "tabloid" => Some((11.0, 17.0)),
        "ledger" => Some((17.0, 11.0)),
        "a0" => Some((33.1, 46.8)),
        "a1" => Some((23.4, 33.1)),
        "a2" => Some((16.54, 23.4)),
        "a3" => Some((11.7, 16.54)),
        "a4" => Some((8.27, 11.7)),
        "a5" => Some((5.83, 8.27)),
        "a6" => Some((4.13, 5.83)),
        _ => None,
    }
}

fn build_print_to_pdf_params(opts: &playright_protocol::PdfOpts) -> Result<Value, EngineError> {
    let scale = opts.scale.unwrap_or(1.0);
    if !(0.1..=2.0).contains(&scale) {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            format!("scale must be between 0.1 and 2, got {scale}"),
            false,
        ));
    }

    let (paper_width, paper_height) = if let Some(ref fmt) = opts.format {
        paper_format_inches(fmt).ok_or_else(|| {
            EngineError::coded(
                ErrorCode::InvalidRequest,
                format!("Unknown paper format: {fmt}"),
                false,
            )
        })?
    } else {
        let w = match opts.width.as_deref() {
            Some(raw) => parse_pdf_length_inches(raw, "width", false)?,
            None => 8.5,
        };
        let h = match opts.height.as_deref() {
            Some(raw) => parse_pdf_length_inches(raw, "height", false)?,
            None => 11.0,
        };
        (w, h)
    };

    let margin_top = match opts.margin.as_ref().and_then(|m| m.top.as_deref()) {
        Some(raw) => parse_pdf_length_inches(raw, "margin.top", true)?,
        None => 0.0,
    };
    let margin_right = match opts.margin.as_ref().and_then(|m| m.right.as_deref()) {
        Some(raw) => parse_pdf_length_inches(raw, "margin.right", true)?,
        None => 0.0,
    };
    let margin_bottom = match opts.margin.as_ref().and_then(|m| m.bottom.as_deref()) {
        Some(raw) => parse_pdf_length_inches(raw, "margin.bottom", true)?,
        None => 0.0,
    };
    let margin_left = match opts.margin.as_ref().and_then(|m| m.left.as_deref()) {
        Some(raw) => parse_pdf_length_inches(raw, "margin.left", true)?,
        None => 0.0,
    };

    Ok(json!({
        "landscape": opts.landscape.unwrap_or(false),
        "displayHeaderFooter": opts.display_header_footer.unwrap_or(false),
        "printBackground": opts.print_background.unwrap_or(false),
        "scale": scale,
        "paperWidth": paper_width,
        "paperHeight": paper_height,
        "marginTop": margin_top,
        "marginBottom": margin_bottom,
        "marginLeft": margin_left,
        "marginRight": margin_right,
        "pageRanges": opts.page_ranges.as_deref().unwrap_or(""),
        "headerTemplate": opts.header_template.as_deref().unwrap_or(""),
        "footerTemplate": opts.footer_template.as_deref().unwrap_or(""),
        "preferCSSPageSize": opts.prefer_css_page_size.unwrap_or(false),
        "generateDocumentOutline": opts.outline.unwrap_or(false),
        "generateTaggedPDF": opts.tagged.unwrap_or(false),
        "transferMode": "ReturnAsBase64",
    }))
}

#[cfg(test)]
mod router_tests {
    use super::*;

    fn state() -> Arc<Mutex<PageTelemetryState>> {
        let mut st = PageTelemetryState::new();
        st.browser_context_id = "ctx".to_string();
        Arc::new(Mutex::new(st))
    }

    fn hdr(v: &str) -> BTreeMap<String, String> {
        BTreeMap::from([("x".to_string(), v.to_string())])
    }

    fn track(st: &mut PageTelemetryState, id: &str, frame: &str, loader: &str) {
        st.in_flight.insert(
            id.to_string(),
            TrackedRequest {
                method: "GET".into(),
                url: format!("http://x/{id}"),
                resource_type: "Fetch".into(),
                failed_status: None,
                request_headers: BTreeMap::new(),
                post_data: None,
                has_post_data: false,
                frame_id: frame.into(),
                loader_id: loader.into(),
                rewritten_url: None,
            },
        );
    }

    #[test]
    fn a_continue_to_another_url_is_kept_for_its_request_only() {
        let mut st = PageTelemetryState::new();
        let mut rx = st.events_tx.subscribe();
        track(&mut st, "N1", "MAIN", "L1");
        track(&mut st, "N2", "MAIN", "L1");
        st.intercept_network_ids.insert("I1".into(), "N1".into());
        st.intercept_network_ids.insert("I2".into(), "N2".into());

        st.settle_intercept("I1", Some("http://x/rewritten"));
        st.settle_intercept("I2", None);

        assert_eq!(st.in_flight["N1"].rewritten_url.as_deref(), Some("http://x/rewritten"));
        assert_eq!(st.in_flight["N2"].rewritten_url, None);
        assert!(st.intercept_network_ids.is_empty(), "a settled intercept is forgotten");
        match rx.try_recv() {
            Ok(EngineRawEvent::Telemetry(TelemetryEventKind::RequestStarted { url, .. })) => {
                assert_eq!(url, "http://x/rewritten");
            }
            other => panic!("expected RequestStarted for rewritten URL, got {other:?}"),
        }
        assert!(
            rx.try_recv().is_err(),
            "unchanged settle_intercept must not emit a duplicate RequestStarted"
        );
    }

    #[test]
    fn a_rewrite_settled_before_chrome_reports_the_request_waits_for_it() {
        let mut st = PageTelemetryState::new();
        st.intercept_network_ids.insert("I3".into(), "N3".into());

        st.settle_intercept("I3", Some("http://x/later"));

        assert!(st.in_flight.is_empty());
        assert_eq!(st.take_early_rewrite("N3", false).as_deref(), Some("http://x/later"));
        assert!(st.early_rewrites.is_empty());

        // Reported first as a redirect hop: the rewrite is dropped, not applied.
        st.intercept_network_ids.insert("I4".into(), "N4".into());
        st.settle_intercept("I4", Some("http://x/other"));
        assert_eq!(st.take_early_rewrite("N4", true), None);
        assert!(st.early_rewrites.is_empty());
    }

    fn in_flight_ids(st: &PageTelemetryState) -> Vec<String> {
        let mut ids: Vec<String> = st.in_flight.keys().cloned().collect();
        ids.sort();
        ids
    }

    #[test]
    fn main_frame_navigation_forgets_the_old_document_and_its_iframes() {
        let mut st = PageTelemetryState::new();
        track(&mut st, "old-main", "MAIN", "L1");
        track(&mut st, "old-iframe", "CHILD", "C1");
        track(&mut st, "new-main", "MAIN", "L2");
        track(&mut st, "no-loader", "MAIN", "");
        track(&mut st, "worker", "", "");
        st.pending_error_bodies
            .insert("old-main".into(), ("GET".into(), "http://x/old-main".into(), 500, NetworkDetail::default()));
        let mut rx = st.events_tx.subscribe();

        st.forget_requests_of_gone_documents("MAIN", Some("L2"), true);

        assert_eq!(in_flight_ids(&st), ["new-main", "no-loader", "worker"]);
        // The 5xx still waiting for its body is reported once, without it.
        match rx.try_recv() {
            Ok(EngineRawEvent::Telemetry(TelemetryEventKind::HttpFailure { url, body_preview, .. })) => {
                assert_eq!(url, "http://x/old-main");
                assert!(body_preview.is_none());
            }
            other => panic!("expected one HttpFailure, got {other:?}"),
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn iframe_navigation_and_removal_touch_that_frame_only() {
        let mut st = PageTelemetryState::new();
        track(&mut st, "main", "MAIN", "L1");
        track(&mut st, "child-old", "CHILD", "C1");
        track(&mut st, "child-new", "CHILD", "C2");
        track(&mut st, "other", "OTHER", "O1");

        st.forget_requests_of_gone_documents("CHILD", Some("C2"), false);
        assert_eq!(in_flight_ids(&st), ["child-new", "main", "other"]);

        st.forget_requests_of_gone_documents("OTHER", None, false);
        assert_eq!(in_flight_ids(&st), ["child-new", "main"]);
    }

    #[tokio::test]
    async fn early_headers_evict_the_oldest_arrival() {
        let mut st = PageTelemetryState::new();
        for i in 0..EARLY_HEADERS_MAX + 5 {
            st.stash_early_headers(format!("r{i}"), hdr("v"));
        }
        assert_eq!(st.early_request_headers.len(), EARLY_HEADERS_MAX);
        for i in 0..5 {
            assert!(!st.early_request_headers.contains_key(&format!("r{i}")), "r{i} should be evicted");
        }
        assert!(st.early_request_headers.contains_key("r5"));
        assert!(st.early_request_headers.contains_key(&format!("r{}", EARLY_HEADERS_MAX + 4)));
        // A second set for a known request merges instead of evicting.
        st.stash_early_headers("r5".to_string(), BTreeMap::from([("y".to_string(), "w".to_string())]));
        assert_eq!(st.early_request_headers.len(), EARLY_HEADERS_MAX);
        assert_eq!(st.early_request_headers["r5"].len(), 2);
    }

    #[tokio::test]
    async fn download_events_wait_for_their_frame_and_keep_the_terminal_progress() {
        let page = state();
        let mut rx = page.lock().await.events_tx.subscribe();
        let dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
        dispatchers.write().await.insert("sess".to_string(), page.clone());
        let mut owners: DownloadOwners = HashMap::new();
        let mut queue = VecDeque::new();
        let begin = json!({ "frameId": "F1", "guid": "g1", "url": "http://x/f", "suggestedFilename": "f.csv" });
        let done = json!({ "guid": "g1", "state": "completed" });
        // Neither the begin nor the (terminal) progress has an owner yet: both are held.
        for (is_begin, params) in [(true, &begin), (false, &done)] {
            if !route_download_event(&dispatchers, &mut owners, is_begin, params).await {
                queue.push_back((std::time::Instant::now(), is_begin, params.clone()));
            }
        }
        assert_eq!(queue.len(), 2);
        retry_unrouted_downloads(&dispatchers, &mut owners, &mut queue).await;
        assert_eq!(queue.len(), 2, "still no page owns frame F1");
        // The page registers its frame: the next retry delivers both, in order.
        page.lock().await.frames.insert("F1".to_string());
        retry_unrouted_downloads(&dispatchers, &mut owners, &mut queue).await;
        assert!(queue.is_empty());
        let mut states = Vec::new();
        while let Ok(EngineRawEvent::Telemetry(TelemetryEventKind::Download { state, path, .. })) = rx.try_recv() {
            states.push((state, path.is_some()));
        }
        assert_eq!(states, vec![("started".to_string(), false), ("completed".to_string(), true)]);
    }

    #[test]
    fn mac_user_agent_without_a_version_never_gets_a_non_mac_host_version() {
        let got = derive_platform_version("Mozilla/5.0 (Macintosh)", "macOS", Some("6.8.0"));
        assert_eq!(got, if cfg!(target_os = "macos") { "6.8.0" } else { "" });
    }

    #[test]
    fn linux_user_agent_never_gets_a_non_linux_host_version() {
        let linux_ua = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";
        let got = derive_platform_version(linux_ua, "Linux", Some("26.2.0"));
        assert_eq!(got, if cfg!(target_os = "linux") { "26.2.0" } else { "" });
    }

    #[test]
    fn derive_ua_metadata_populates_vendor_brand_and_platform_version() {
        let mac_chrome = derive_ua_metadata(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.7499.41 Safari/537.36",
            "Chrome/143.0.7499.41",
            Some(Path::new("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")),
            Some("15.4.1"),
        )
        .expect("derived metadata");
        let brands: Vec<&str> = mac_chrome["brands"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["brand"].as_str())
            .collect();
        assert!(brands.contains(&"Chromium"), "brands={brands:?}");
        assert!(brands.contains(&"Google Chrome"), "brands={brands:?}");
        assert_eq!(
            mac_chrome["fullVersionList"]
                .as_array()
                .unwrap()
                .iter()
                .find(|b| b["brand"] == "Google Chrome")
                .and_then(|b| b["version"].as_str()),
            Some("143.0.7499.41")
        );
        assert_eq!(mac_chrome["platform"], "macOS");
        let expected_mac_ver = if cfg!(target_os = "macos") {
            "15.4.1"
        } else {
            "10.15.7"
        };
        assert_eq!(mac_chrome["platformVersion"], expected_mac_ver);

        // Google Chrome in `--headless=new` reports `HeadlessChrome/...` in Browser.getVersion
        // and navigator.userAgent, yet keeps `"Google Chrome"` in `userAgentData.brands`.
        let mac_headless_chrome = derive_ua_metadata(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/143.0.7499.41 Safari/537.36",
            "HeadlessChrome/143.0.7499.41",
            Some(Path::new("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")),
            Some("15.4.1"),
        )
        .expect("mac headless chrome metadata");
        assert!(mac_headless_chrome["brands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["brand"] == "Google Chrome"));

        let headless_linux = derive_ua_metadata(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/146.0.7680.153 Safari/537.36",
            "HeadlessChrome/146.0.7680.153",
            Some(Path::new("/opt/playright/browsers/chromium-146/chrome-headless-shell")),
            Some("6.8.0"),
        )
        .expect("headless metadata");
        let hl_brands: Vec<&str> = headless_linux["brands"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["brand"].as_str())
            .collect();
        assert!(hl_brands.contains(&"Chromium"));
        assert!(hl_brands.contains(&"HeadlessChrome"), "brands={hl_brands:?}");
        assert_eq!(headless_linux["platform"], "Linux");
        // Only a Linux host knows a Linux version; any other host's version is never borrowed.
        assert_eq!(
            headless_linux["platformVersion"],
            if cfg!(target_os = "linux") { "6.8.0" } else { "" }
        );

        let unbranded = derive_ua_metadata(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36",
            "Chrome/140.0.0.0",
            Some(Path::new("/usr/bin/chromium")),
            Some("6.5.12"),
        )
        .expect("unbranded metadata");
        let ub_brands: Vec<&str> = unbranded["brands"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["brand"].as_str())
            .collect();
        assert_eq!(ub_brands, vec!["Chromium", "Not.A/Brand"]);

        let win = derive_ua_metadata(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.1.2 Safari/537.36 Edg/142.0.1.2",
            "Chrome/142.0.1.2",
            None,
            None,
        )
        .expect("windows edge metadata");
        assert_eq!(win["platform"], "Windows");
        assert_eq!(win["platformVersion"], "10.0.0");
        assert!(win["brands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["brand"] == "Microsoft Edge" && b["version"] == "142"));

        let opt_chrome = derive_ua_metadata(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/146.0.0.0 Safari/537.36",
            "HeadlessChrome/146.0.0.0",
            Some(Path::new("/opt/google/chrome/chrome")),
            Some("6.8.0"),
        )
        .expect("opt google chrome metadata");
        assert!(opt_chrome["brands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["brand"] == "Google Chrome"));

        let cft = derive_ua_metadata(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36",
            "Chrome/146.0.0.0",
            Some(Path::new("/Applications/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing")),
            Some("15.4.1"),
        )
        .expect("chrome for testing metadata");
        assert!(cft["brands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["brand"] == "Google Chrome for Testing"));
    }

    #[test]
    fn print_to_pdf_defaults_match_playwright() {
        let params = build_print_to_pdf_params(&playright_protocol::PdfOpts::default())
            .expect("default pdf params");
        assert_eq!(params["landscape"], false);
        assert_eq!(params["displayHeaderFooter"], false);
        assert_eq!(params["printBackground"], false);
        assert_eq!(params["scale"], 1.0);
        assert_eq!(params["paperWidth"], 8.5);
        assert_eq!(params["paperHeight"], 11.0);
        assert_eq!(params["marginTop"], 0.0);
        assert_eq!(params["marginBottom"], 0.0);
        assert_eq!(params["marginLeft"], 0.0);
        assert_eq!(params["marginRight"], 0.0);
        assert_eq!(params["pageRanges"], "");
        assert_eq!(params["headerTemplate"], "");
        assert_eq!(params["footerTemplate"], "");
        assert_eq!(params["preferCSSPageSize"], false);
        assert_eq!(params["generateDocumentOutline"], false);
        assert_eq!(params["generateTaggedPDF"], false);
        assert_eq!(params["transferMode"], "ReturnAsBase64");
    }

    #[test]
    fn print_to_pdf_formats_units_and_validation() {
        // Case-insensitive paper format takes priority over width/height.
        let a4 = build_print_to_pdf_params(&playright_protocol::PdfOpts {
            format: Some("a4".to_string()),
            width: Some("200px".to_string()),
            height: Some("300px".to_string()),
            landscape: Some(true),
            print_background: Some(true),
            scale: Some(0.5),
            margin: Some(playright_protocol::PdfMargin {
                top: Some("1in".to_string()),
                right: Some("2.54cm".to_string()),
                bottom: Some("25.4mm".to_string()),
                left: Some("96px".to_string()),
            }),
            page_ranges: Some("1-2".to_string()),
            display_header_footer: Some(true),
            header_template: Some("<span>H</span>".to_string()),
            footer_template: Some("<span>F</span>".to_string()),
            prefer_css_page_size: Some(true),
            outline: Some(true),
            tagged: Some(true),
        })
        .expect("a4 params");
        assert_eq!(a4["paperWidth"], 8.27);
        assert_eq!(a4["paperHeight"], 11.7);
        assert_eq!(a4["landscape"], true);
        assert_eq!(a4["printBackground"], true);
        assert_eq!(a4["scale"], 0.5);
        assert!((a4["marginTop"].as_f64().unwrap() - 1.0).abs() < 1e-9);
        assert!((a4["marginRight"].as_f64().unwrap() - 1.0).abs() < 1e-9);
        assert!((a4["marginBottom"].as_f64().unwrap() - 1.0).abs() < 1e-9);
        assert!((a4["marginLeft"].as_f64().unwrap() - 1.0).abs() < 1e-9);
        assert_eq!(a4["pageRanges"], "1-2");
        assert_eq!(a4["displayHeaderFooter"], true);
        assert_eq!(a4["headerTemplate"], "<span>H</span>");
        assert_eq!(a4["footerTemplate"], "<span>F</span>");
        assert_eq!(a4["preferCSSPageSize"], true);
        assert_eq!(a4["generateDocumentOutline"], true);
        assert_eq!(a4["generateTaggedPDF"], true);

        // Custom width/height with unitless CSS px and inches.
        let custom = build_print_to_pdf_params(&playright_protocol::PdfOpts {
            width: Some("480".to_string()),
            height: Some("6in".to_string()),
            ..Default::default()
        })
        .expect("custom dimensions");
        assert!((custom["paperWidth"].as_f64().unwrap() - 5.0).abs() < 1e-9);
        assert!((custom["paperHeight"].as_f64().unwrap() - 6.0).abs() < 1e-9);

        // Unknown format rejected with InvalidRequest.
        let err = build_print_to_pdf_params(&playright_protocol::PdfOpts {
            format: Some("B5".to_string()),
            ..Default::default()
        })
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidRequest);

        // Out-of-range scale rejected with InvalidRequest.
        for bad_scale in [0.05, 2.5, f64::NAN] {
            let err = build_print_to_pdf_params(&playright_protocol::PdfOpts {
                scale: Some(bad_scale),
                ..Default::default()
            })
            .unwrap_err();
            assert_eq!(err.code(), ErrorCode::InvalidRequest);
        }

        // Invalid unit rejected with InvalidRequest.
        let err = build_print_to_pdf_params(&playright_protocol::PdfOpts {
            width: Some("10em".to_string()),
            ..Default::default()
        })
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidRequest);
    }

    #[test]
    fn media_emulation_merges_and_resets_contrast() {
        let mut state = MediaEmulation::default();
        assert_eq!(state.cdp_params(), json!({ "media": "", "features": [] }));

        state.apply(None, Some("dark"), None, None, Some("more"));
        assert_eq!(
            state.cdp_params(),
            json!({
                "media": "",
                "features": [
                    { "name": "prefers-color-scheme", "value": "dark" },
                    { "name": "prefers-contrast", "value": "more" }
                ]
            })
        );

        // Omitting contrast preserves it while updating another dimension.
        state.apply(Some("print"), None, Some("reduce"), None, None);
        assert_eq!(
            state.cdp_params(),
            json!({
                "media": "print",
                "features": [
                    { "name": "prefers-color-scheme", "value": "dark" },
                    { "name": "prefers-reduced-motion", "value": "reduce" },
                    { "name": "prefers-contrast", "value": "more" }
                ]
            })
        );

        // Changing contrast to no-preference updates only prefers-contrast.
        state.apply(None, None, None, None, Some("no-preference"));
        assert_eq!(
            state.cdp_params(),
            json!({
                "media": "print",
                "features": [
                    { "name": "prefers-color-scheme", "value": "dark" },
                    { "name": "prefers-reduced-motion", "value": "reduce" },
                    { "name": "prefers-contrast", "value": "no-preference" }
                ]
            })
        );

        // Resetting contrast via "null" removes prefers-contrast while keeping the rest.
        state.apply(None, None, None, None, Some("null"));
        assert_eq!(
            state.cdp_params(),
            json!({
                "media": "print",
                "features": [
                    { "name": "prefers-color-scheme", "value": "dark" },
                    { "name": "prefers-reduced-motion", "value": "reduce" }
                ]
            })
        );
    }

    #[test]
    fn http_credentials_helpers_handle_origins_and_always_headers() {
        assert!(origins_match("http://localhost:8080", "http://localhost:8080/api"));
        assert!(origins_match("HTTP://EXAMPLE.COM:80", "http://example.com"));
        assert!(!origins_match("http://localhost:8080", "http://localhost:8081"));
        assert!(!origins_match("https://example.com", "http://example.com"));

        let always_all = HttpCredentialsSpec {
            username: "alice".to_string(),
            password: "s3cr3t".to_string(),
            origin: None,
            send: Some("always".to_string()),
        };
        let merged = merge_always_auth_headers(&BTreeMap::new(), Some(&always_all));
        assert_eq!(
            merged.get("Authorization").map(String::as_str),
            Some("Basic YWxpY2U6czNjcjN0")
        );

        // Explicit Authorization header is not overwritten.
        let mut custom = BTreeMap::new();
        custom.insert("authorization".to_string(), "Bearer tok".to_string());
        let merged_custom = merge_always_auth_headers(&custom, Some(&always_all));
        assert_eq!(merged_custom.len(), 1);
        assert_eq!(merged_custom.get("authorization").map(String::as_str), Some("Bearer tok"));

        // Origin-scoped send: always uses Fetch pattern rather than global extra headers.
        let always_scoped = HttpCredentialsSpec {
            username: "alice".to_string(),
            password: "s3cr3t".to_string(),
            origin: Some("http://127.0.0.1:9000".to_string()),
            send: Some("always".to_string()),
        };
        assert!(merge_always_auth_headers(&BTreeMap::new(), Some(&always_scoped)).is_empty());
        assert_eq!(
            fetch_enable_params_for_auth(&always_scoped),
            json!({
                "handleAuthRequests": true,
                "patterns": [{ "urlPattern": "http://127.0.0.1:9000*", "requestStage": "Request" }],
            })
        );

        let always_unnormalized = HttpCredentialsSpec {
            username: "alice".to_string(),
            password: "s3cr3t".to_string(),
            origin: Some("HTTP://EXAMPLE.COM:80/".to_string()),
            send: Some("always".to_string()),
        };
        assert_eq!(
            fetch_enable_params_for_auth(&always_unnormalized),
            json!({
                "handleAuthRequests": true,
                "patterns": [{ "urlPattern": "http://example.com*", "requestStage": "Request" }],
            })
        );
    }

    #[test]
    fn cdp_console_preview_and_location_extraction() {
        let obj_preview = json!({
            "type": "object",
            "description": "Object",
            "overflow": false,
            "properties": [
                { "name": "a", "type": "number", "value": "42" },
                { "name": "b", "type": "string", "value": "hello" },
                { "name": "c", "type": "boolean", "value": "true" },
                { "name": "d", "type": "object", "subtype": "null", "value": "null" }
            ]
        });
        assert_eq!(
            parse_cdp_preview_value(&obj_preview),
            Some(json!({ "a": 42, "b": "hello", "c": true, "d": null }))
        );

        let arr_preview = json!({
            "type": "object",
            "subtype": "array",
            "overflow": false,
            "properties": [
                { "name": "0", "type": "number", "value": "1" },
                { "name": "1", "type": "string", "value": "two" }
            ]
        });
        assert_eq!(
            parse_cdp_preview_value(&arr_preview),
            Some(json!([1, "two"]))
        );

        let overflow_preview = json!({
            "type": "object",
            "overflow": true,
            "properties": [{ "name": "a", "type": "number", "value": "1" }]
        });
        assert_eq!(parse_cdp_preview_value(&overflow_preview), None);

        let params = json!({
            "stackTrace": {
                "callFrames": [
                    {
                        "functionName": "logIt",
                        "url": "http://127.0.0.1:8080/script.js",
                        "lineNumber": 9,
                        "columnNumber": 14
                    }
                ]
            }
        });
        assert_eq!(
            extract_cdp_console_location(&params),
            Some(ConsoleLocation {
                url: "http://127.0.0.1:8080/script.js".to_string(),
                line_number: 9,
                column_number: 14,
            })
        );
        assert_eq!(extract_cdp_console_location(&json!({})), None);
    }

    fn make_test_page(
        conn: &Arc<CdpConnection>,
        target_id: &str,
        cdp_session_id: &str,
        telemetry: Arc<Mutex<PageTelemetryState>>,
    ) -> ChromiumPage {
        let events_tx = {
            let g = telemetry.try_lock().expect("uncontended test telemetry");
            g.events_tx.clone()
        };
        ChromiumPage {
            conn: Arc::clone(conn),
            target_id: target_id.to_string(),
            cdp_session_id: cdp_session_id.to_string(),
            telemetry,
            events_tx,
            viewport: Arc::new(Mutex::new(ViewportConfig {
                width: 1280,
                height: 800,
                device_scale_factor: 1.0,
            })),
            headless: true,
            binary_path: Arc::from(Path::new("/usr/bin/chromium")),
            mouse: std::sync::Mutex::new(MouseState::default()),
            browser_context_id: "bctx-1".to_string(),
            raw_sessions: Mutex::new(HashMap::new()),
            is_mobile: false,
            user_agent: None,
            http_credentials: None,
            javascript_enabled: true,
            screencast_task: Mutex::new(None),
            handles: Mutex::new(CdpHandleRegistry::default()),
        }
    }

    #[tokio::test]
    async fn focus_emulation_is_enabled_per_session_without_per_action_bring_to_front() {
        let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
        type CommandLog = Arc<std::sync::Mutex<Vec<(Option<String>, String)>>>;
        let seen_commands: CommandLog = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen_commands);

        // 1x1 transparent PNG in base64 for `Page.captureScreenshot`.
        const TINY_PNG_B64: &str =
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                let id = cmd["id"].as_u64().unwrap();
                let sid = cmd["sessionId"].as_str().map(ToString::to_string);
                let method = cmd["method"].as_str().unwrap_or_default().to_string();
                seen_clone
                    .lock()
                    .unwrap()
                    .push((sid.clone(), method.clone()));
                let result = match method.as_str() {
                    "Page.captureScreenshot" => json!({ "data": TINY_PNG_B64 }),
                    "DOM.resolveNode" => json!({ "object": { "objectId": "obj-node-1" } }),
                    "Runtime.callFunctionOn" => {
                        let decl = cmd["params"]["functionDeclaration"].as_str().unwrap_or("");
                        if decl.contains("isConnected") {
                            json!({ "result": { "type": "boolean", "value": true } })
                        } else {
                            json!({
                                "result": {
                                    "type": "object",
                                    "value": { "status": "ready", "x": 10.0, "y": 20.0 }
                                }
                            })
                        }
                    }
                    _ => json!({}),
                };
                let _ = msg_tx.send(json!({ "id": id, "sessionId": sid, "result": result }));
            }
        });

        prime_target_activity(&conn, "tab-a").await;
        prime_target_activity(&conn, "tab-b").await;

        let mut st_a = PageTelemetryState::new();
        st_a.init_main_frame("target-a".into(), "tab-a".into());
        let mut st_b = PageTelemetryState::new();
        st_b.init_main_frame("target-b".into(), "tab-b".into());
        let page_a = make_test_page(&conn, "target-a", "tab-a", Arc::new(Mutex::new(st_a)));
        let page_b = make_test_page(&conn, "target-b", "tab-b", Arc::new(Mutex::new(st_b)));

        // Interleave pointer, touch, wheel, actionability, screenshot, and lifecycle wakeups across both tabs.
        page_a
            .check_actionability(Some(42), None, None, None, false, 500)
            .await
            .unwrap();
        page_b
            .mouse_click(12.0, 24.0, MouseButton::Left, 1)
            .await
            .unwrap();
        page_a.mouse_down(MouseButton::Left, 1).await.unwrap();
        page_a.mouse_up(MouseButton::Left, 1).await.unwrap();
        page_b.mouse_wheel(0.0, 120.0).await.unwrap();
        page_a.touchscreen_tap(15.0, 30.0).await.unwrap();
        page_b.capture_trace_jpeg(60).await.unwrap();
        page_a
            .capture_frame(CaptureOptions {
                full_page: false,
                omit_background: false,
            })
            .await
            .unwrap();
        page_b
            .set_lifecycle_state(LifecycleState::Active)
            .await
            .unwrap();

        {
            let log = seen_commands.lock().unwrap();
            assert!(
                log.iter().any(|(s, m)| s.as_deref() == Some("tab-a")
                    && m == "Emulation.setFocusEmulationEnabled"),
                "tab-a must receive Emulation.setFocusEmulationEnabled"
            );
            assert!(
                log.iter().any(|(s, m)| s.as_deref() == Some("tab-b")
                    && m == "Emulation.setFocusEmulationEnabled"),
                "tab-b must receive Emulation.setFocusEmulationEnabled"
            );
            assert!(
                !log.iter().any(|(_, m)| m == "Page.bringToFront"),
                "actions/screenshots must NEVER send Page.bringToFront in shared headless sessions: {log:?}"
            );
        }

        // Explicit `page.bringToFront()` still dispatches `Page.bringToFront` on that session.
        page_b.bring_to_front().await.unwrap();
        {
            let log = seen_commands.lock().unwrap();
            let fronts: Vec<_> = log
                .iter()
                .filter(|(_, m)| m == "Page.bringToFront")
                .collect();
            assert_eq!(fronts.len(), 1);
            assert_eq!(fronts[0].0.as_deref(), Some("tab-b"));
        }
    }

    #[tokio::test]
    async fn oopif_attach_initializes_domains_and_routes_dialogs_and_intercepts_to_originating_session() {
        let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
        let wire_log: Arc<std::sync::Mutex<Vec<Value>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let wire_clone = Arc::clone(&wire_log);
        let msg_tx_responder = msg_tx.clone();

        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                let id = cmd["id"].as_u64().unwrap();
                let sid = cmd["sessionId"].as_str().map(ToString::to_string);
                wire_clone.lock().unwrap().push(cmd);
                let _ = msg_tx_responder.send(json!({
                    "id": id,
                    "sessionId": sid,
                    "result": { "identifier": "script-1" }
                }));
            }
        });

        let dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
        let download_notify = Arc::new(Notify::new());
        let shutting_down = Arc::new(AtomicBool::new(false));

        let ctx_scripts = Arc::new(Mutex::new(vec!["window.__ctx_init = 1;".to_string()]));
        let ctx_headers = Arc::new(Mutex::new(BTreeMap::from([(
            "x-tenant".to_string(),
            "acme".to_string(),
        )])));
        let ctx_offline = Arc::new(AtomicBool::new(true));

        let mut st = PageTelemetryState::new();
        st.init_main_frame("main-frame".into(), "main-sid".into());
        st.context_init_scripts = Some(ctx_scripts);
        st.page_init_scripts = vec!["window.__page_init = 2;".to_string()];
        st.context_extra_headers = Some(ctx_headers);
        st.context_offline = Some(ctx_offline);
        st.user_agent = Some("PlayRightTestUA/1.0".to_string());
        let telemetry = Arc::new(Mutex::new(st));
        dispatchers
            .write()
            .await
            .insert("main-sid".to_string(), Arc::clone(&telemetry));

        let main_rx = conn.subscribe_session("main-sid");
        spawn_cdp_session_event_router(
            "main-sid".to_string(),
            main_rx,
            Arc::clone(&conn),
            Arc::clone(&telemetry),
            dispatchers.clone(),
            Arc::clone(&download_notify),
            Arc::clone(&shutting_down),
        );

        let page = make_test_page(&conn, "main-frame", "main-sid", Arc::clone(&telemetry));
        page.set_fetch_patterns(vec!["*://*/api/*".to_string()])
            .await
            .unwrap();
        page.set_dialog_interception(true).await.unwrap();

        // 1. Attach an OOPIF (`type: "iframe"`, `waitingForDebugger: true`).
        msg_tx
            .send(json!({
                "sessionId": "main-sid",
                "method": "Target.attachedToTarget",
                "params": {
                    "sessionId": "oopif-sid",
                    "targetInfo": {
                        "type": "iframe",
                        "targetId": "frame-oopif",
                        "url": "https://sub.example.test/widget"
                    },
                    "waitingForDebugger": true
                }
            }))
            .unwrap();

        // Wait until `Runtime.runIfWaitingForDebugger` arrives on `oopif-sid`.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let done = wire_log.lock().unwrap().iter().any(|c| {
                c["sessionId"].as_str() == Some("oopif-sid")
                    && c["method"].as_str() == Some("Runtime.runIfWaitingForDebugger")
            });
            if done {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for OOPIF initialization"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        {
            let log = wire_log.lock().unwrap();
            let oopif_cmds: Vec<&Value> = log
                .iter()
                .filter(|c| c["sessionId"].as_str() == Some("oopif-sid"))
                .collect();
            let methods: Vec<&str> = oopif_cmds
                .iter()
                .filter_map(|c| c["method"].as_str())
                .collect();
            let resume_pos = methods
                .iter()
                .position(|&m| m == "Runtime.runIfWaitingForDebugger")
                .expect("runIfWaitingForDebugger sent");
            for required in [
                "Page.enable",
                "Runtime.enable",
                "Network.enable",
                "DOM.enable",
                "Emulation.setFocusEmulationEnabled",
                "Page.addScriptToEvaluateOnNewDocument",
                "Network.setExtraHTTPHeaders",
                "Network.emulateNetworkConditions",
                "Emulation.setUserAgentOverride",
                "Fetch.enable",
            ] {
                let pos = methods
                    .iter()
                    .position(|&m| m == required)
                    .unwrap_or_else(|| panic!("missing {required} on OOPIF: {methods:?}"));
                assert!(
                    pos < resume_pos,
                    "{required} (pos {pos}) must execute BEFORE Runtime.runIfWaitingForDebugger (pos {resume_pos})"
                );
            }
            let new_doc_sources: Vec<&str> = oopif_cmds
                .iter()
                .filter(|c| c["method"].as_str() == Some("Page.addScriptToEvaluateOnNewDocument"))
                .filter_map(|c| c["params"]["source"].as_str())
                .collect();
            assert!(new_doc_sources.iter().any(|s| s.contains("__ctx_init")));
            assert!(new_doc_sources.iter().any(|s| s.contains("__page_init")));
        }

        // 2. Emit `Fetch.requestPaused` on BOTH `oopif-sid` and `main-sid` and verify resolutions
        //    target their exact originating `cdp_session_id`.
        msg_tx
            .send(json!({
                "sessionId": "oopif-sid",
                "method": "Fetch.requestPaused",
                "params": {
                    "requestId": "fetch-oopif-1",
                    "networkId": "net-oopif-1",
                    "resourceType": "Fetch",
                    "request": { "url": "https://sub.example.test/api/data", "method": "GET", "headers": {} }
                }
            }))
            .unwrap();
        msg_tx
            .send(json!({
                "sessionId": "main-sid",
                "method": "Fetch.requestPaused",
                "params": {
                    "requestId": "fetch-main-1",
                    "networkId": "net-main-1",
                    "resourceType": "Fetch",
                    "request": { "url": "https://main.example.test/api/root", "method": "GET", "headers": {} }
                }
            }))
            .unwrap();

        let p1 = page.poll_route_intercept(1000).await.unwrap().expect("intercept 1");
        let p2 = page.poll_route_intercept(1000).await.unwrap().expect("intercept 2");
        for p in [p1, p2] {
            if p.intercept_id == "fetch-oopif-1" {
                assert_eq!(p.frame_origin.as_deref(), Some("https://sub.example.test"));
                page.resolve_route_intercept(
                    &p.intercept_id,
                    RouteResolution::Fulfill {
                        status: 200,
                        headers: BTreeMap::new(),
                        body_base64: None,
                    },
                )
                .await
                .unwrap();
            } else {
                assert_eq!(p.intercept_id, "fetch-main-1");
                page.resolve_route_intercept(
                    &p.intercept_id,
                    RouteResolution::Abort { error_reason: None },
                )
                .await
                .unwrap();
            }
        }

        // 3. Emit queued `Page.javascriptDialogOpening` across `oopif-sid` AND `main-sid` simultaneously.
        msg_tx
            .send(json!({
                "sessionId": "oopif-sid",
                "method": "Page.javascriptDialogOpening",
                "params": { "type": "confirm", "message": "oopif-confirm" }
            }))
            .unwrap();
        msg_tx
            .send(json!({
                "sessionId": "main-sid",
                "method": "Page.javascriptDialogOpening",
                "params": { "type": "prompt", "message": "main-prompt", "defaultPrompt": "d" }
            }))
            .unwrap();

        let d1 = page.poll_dialog(1000).await.unwrap().expect("dialog 1");
        let d2 = page.poll_dialog(1000).await.unwrap().expect("dialog 2");
        for d in [d1, d2] {
            if d.message == "oopif-confirm" {
                page.resolve_dialog(&d.dialog_id, true, None).await.unwrap();
            } else {
                assert_eq!(d.message, "main-prompt");
                page.resolve_dialog(&d.dialog_id, true, Some("ok"))
                    .await
                    .unwrap();
            }
        }

        {
            let log = wire_log.lock().unwrap();
            let fulfill = log
                .iter()
                .find(|c| c["method"].as_str() == Some("Fetch.fulfillRequest"))
                .expect("Fetch.fulfillRequest sent");
            assert_eq!(fulfill["sessionId"].as_str(), Some("oopif-sid"));
            assert_eq!(fulfill["params"]["requestId"].as_str(), Some("fetch-oopif-1"));

            let abort = log
                .iter()
                .find(|c| c["method"].as_str() == Some("Fetch.failRequest"))
                .expect("Fetch.failRequest sent");
            assert_eq!(abort["sessionId"].as_str(), Some("main-sid"));
            assert_eq!(abort["params"]["requestId"].as_str(), Some("fetch-main-1"));

            let dlg_calls: Vec<&Value> = log
                .iter()
                .filter(|c| c["method"].as_str() == Some("Page.handleJavaScriptDialog"))
                .collect();
            assert_eq!(dlg_calls.len(), 2);
            assert!(dlg_calls.iter().any(|c| {
                c["sessionId"].as_str() == Some("oopif-sid")
                    && c["params"]["accept"].as_bool() == Some(true)
                    && c["params"].get("promptText").is_none()
            }));
            assert!(dlg_calls.iter().any(|c| {
                c["sessionId"].as_str() == Some("main-sid")
                    && c["params"]["promptText"].as_str() == Some("ok")
            }));
        }
    }

    #[tokio::test]
    async fn notify_poller_never_misses_wakeups_under_concurrent_races() {
        let telemetry = state();
        const TOTAL: u64 = 300;

        let prod_tel = Arc::clone(&telemetry);
        let producer = tokio::spawn(async move {
            for i in 1..=TOTAL {
                if i % 3 == 0 {
                    tokio::task::yield_now().await;
                }
                let mut g = prod_tel.lock().await;
                g.dialog_queue.push_back(InterceptedDialogPayload {
                    dialog_id: format!("dlg-{i}"),
                    dialog_type: "alert".to_string(),
                    message: i.to_string(),
                    default_value: None,
                });
                g.dialog_notify.notify_one();
            }
        });

        let cons1_tel = Arc::clone(&telemetry);
        let cons1 = tokio::spawn(async move {
            let mut got = Vec::new();
            while let Some(item) = poll_telemetry_queue(
                &cons1_tel,
                150,
                |g| g.dialog_queue.pop_front(),
                |g| Arc::clone(&g.dialog_notify),
            )
            .await
            {
                got.push(item.message.parse::<u64>().unwrap());
            }
            got
        });

        let cons2_tel = Arc::clone(&telemetry);
        let cons2 = tokio::spawn(async move {
            let mut got = Vec::new();
            while let Some(item) = poll_telemetry_queue(
                &cons2_tel,
                150,
                |g| g.dialog_queue.pop_front(),
                |g| Arc::clone(&g.dialog_notify),
            )
            .await
            {
                got.push(item.message.parse::<u64>().unwrap());
            }
            got
        });

        producer.await.unwrap();
        let mut all = cons1.await.unwrap();
        all.extend(cons2.await.unwrap());
        all.sort_unstable();
        let expected: Vec<u64> = (1..=TOTAL).collect();
        assert_eq!(all, expected);
    }

    #[tokio::test]
    async fn event_driven_load_wait_and_about_blank_popup_settle_promptly_without_busy_polling() {
        let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
        let ready_state = Arc::new(std::sync::Mutex::new("loading".to_string()));
        let popup_url = Arc::new(std::sync::Mutex::new("about:blank".to_string()));
        let eval_count = Arc::new(AtomicUsize::new(0));

        let rs_clone = Arc::clone(&ready_state);
        let pop_url_clone = Arc::clone(&popup_url);
        let eval_cnt_clone = Arc::clone(&eval_count);
        let msg_tx_resp = msg_tx.clone();

        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                let id = cmd["id"].as_u64().unwrap();
                let sid = cmd["sessionId"].as_str().map(ToString::to_string);
                let method = cmd["method"].as_str().unwrap_or_default();
                let result = match method {
                    "Runtime.evaluate" => {
                        let expr = cmd["params"]["expression"].as_str().unwrap_or("");
                        if expr == "document.readyState" {
                            eval_cnt_clone.fetch_add(1, Ordering::Relaxed);
                            let cur = rs_clone.lock().unwrap().clone();
                            json!({ "result": { "type": "string", "value": cur } })
                        } else {
                            let u = pop_url_clone.lock().unwrap().clone();
                            json!({ "result": { "type": "object", "value": { "u": u, "r": "complete" } } })
                        }
                    }
                    "Target.getTargetInfo" => {
                        let u = pop_url_clone.lock().unwrap().clone();
                        json!({ "targetInfo": { "url": u } })
                    }
                    _ => json!({}),
                };
                let _ = msg_tx_resp.send(json!({ "id": id, "sessionId": sid, "result": result }));
            }
        });

        let mut st = PageTelemetryState::new();
        st.init_main_frame("main-t".into(), "main-s".into());
        let page = make_test_page(&conn, "main-t", "main-s", Arc::new(Mutex::new(st)));

        // 1. `wait_load_event` waits passively for `Page.domContentEventFired` instead of 4ms polling.
        let rs_flip = Arc::clone(&ready_state);
        let tx_flip = msg_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            *rs_flip.lock().unwrap() = "interactive".to_string();
            let _ = tx_flip.send(json!({
                "sessionId": "main-s",
                "method": "Page.domContentEventFired",
                "params": { "timestamp": 1.0 }
            }));
        });
        page.wait_load_event(2000).await.unwrap();
        let evals = eval_count.load(Ordering::Relaxed);
        assert!(
            evals <= 3,
            "expected event-driven readyState checks (<=3), got {evals} busy-poll evaluations"
        );

        // 2. True `window.open('about:blank')` settles after the ~60ms grace window (well under 1.2s).
        let dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
        let mut pop_st = PageTelemetryState::new();
        pop_st.init_main_frame("pop-t".into(), "pop-s".into());
        let pop_tel = Arc::new(Mutex::new(pop_st));
        let events_tx = pop_tel.lock().await.events_tx.clone();
        let child_ctx = ChromiumContext {
            conn: Arc::clone(&conn),
            browser_context_id: "bctx-1".to_string(),
            target_id: "pop-t".to_string(),
            cdp_session_id: "pop-s".to_string(),
            telemetry: pop_tel,
            events_tx,
            page_dispatchers: dispatchers,
            download_retry_notify: Arc::new(Notify::new()),
            shutting_down: Arc::new(AtomicBool::new(false)),
            viewport: Arc::new(Mutex::new(ViewportConfig {
                width: 1280,
                height: 800,
                device_scale_factor: 1.0,
            })),
            owns_browser_context: false,
            init_scripts: Arc::new(Mutex::new(Vec::new())),
            extra_headers: Arc::new(Mutex::new(BTreeMap::new())),
            known_targets: Arc::new(Mutex::new(HashSet::new())),
            context_sessions: Arc::new(Mutex::new(HashSet::new())),
            origin_seeds: Arc::new(Mutex::new(HashMap::new())),
            target_create_lock: Arc::new(Mutex::new(())),
            headless: true,
            binary_path: Arc::from(Path::new("/usr/bin/chromium")),
            permissions: Arc::new(Mutex::new(BTreeMap::new())),
            ignore_https_errors: false,
            offline: Arc::new(AtomicBool::new(false)),
            geolocation: Arc::new(Mutex::new(None)),
            is_mobile: false,
            has_touch: false,
            user_agent: None,
            http_credentials: None,
            javascript_enabled: true,
        };

        let t0 = tokio::time::Instant::now();
        child_ctx
            .settle_popup_initial_navigation(
                &child_ctx,
                "about:blank",
                t0 + Duration::from_secs(5),
            )
            .await;
        assert!(
            t0.elapsed() < Duration::from_millis(350),
            "about:blank popup must not stall 1,200ms (took {:?})",
            t0.elapsed()
        );
    }

    #[tokio::test]
    async fn release_object_group_batches_ref_cleanup_and_extract_interactive_pipelines_describe_node() {
        let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
        let wire_log: Arc<std::sync::Mutex<Vec<Value>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let max_inflight_describe = Arc::new(AtomicUsize::new(0));
        let wire_clone = Arc::clone(&wire_log);
        let max_describe_clone = Arc::clone(&max_inflight_describe);

        tokio::spawn(async move {
            let mut next_oid = 1u64;
            while let Some(cmd) = cmd_rx.recv().await {
                // If this is the first `DOM.describeNode` in a batch, pause briefly and drain all
                // pipelined `DOM.describeNode` commands already queued on the pipe before replying!
                if cmd["method"].as_str() == Some("DOM.describeNode") {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    let mut batch = vec![cmd];
                    while let Ok(more) = cmd_rx.try_recv() {
                        batch.push(more);
                    }
                    let describe_in_batch = batch
                        .iter()
                        .filter(|c| c["method"].as_str() == Some("DOM.describeNode"))
                        .count();
                    max_describe_clone.fetch_max(describe_in_batch, Ordering::Relaxed);
                    for item in batch {
                        let id = item["id"].as_u64().unwrap();
                        let sid = item["sessionId"].as_str().map(ToString::to_string);
                        let bnid = id as i64 + 100;
                        wire_clone.lock().unwrap().push(item);
                        let _ = msg_tx.send(json!({
                            "id": id,
                            "sessionId": sid,
                            "result": { "node": { "backendNodeId": bnid } }
                        }));
                    }
                    continue;
                }

                let id = cmd["id"].as_u64().unwrap();
                let sid = cmd["sessionId"].as_str().map(ToString::to_string);
                let method = cmd["method"].as_str().unwrap_or_default().to_string();
                let return_by_val = cmd["params"]["returnByValue"].as_bool().unwrap_or(false);
                let expr = cmd["params"]["expression"].as_str().unwrap_or("").to_string();
                wire_clone.lock().unwrap().push(cmd);

                let result = match method.as_str() {
                    "Runtime.evaluate" if !return_by_val => {
                        let oid = format!("oid-{next_oid}");
                        next_oid += 1;
                        json!({ "result": { "type": "object", "subtype": "node", "description": "div", "objectId": oid } })
                    }
                    "Runtime.evaluate" => {
                        if expr.contains("__pr_last_nodes") || expr.contains("extract") || expr.contains("maxBadges") || expr.len() > 64 {
                            let elems: Vec<Value> = (0..10)
                                .map(|i| {
                                    json!({
                                        "role": "button",
                                        "name": format!("Btn {i}"),
                                        "value": null,
                                        "placeholder": null,
                                        "disabled": false,
                                        "checked": null,
                                        "x": 0.0,
                                        "y": 0.0,
                                        "width": 50.0,
                                        "height": 20.0,
                                        "fallback_css": format!("#b{i}"),
                                        "backend_node_id": null
                                    })
                                })
                                .collect();
                            json!({ "result": { "type": "object", "value": elems } })
                        } else {
                            json!({ "result": { "type": "undefined" } })
                        }
                    }
                    "Runtime.callFunctionOn" if !return_by_val => {
                        let oid = format!("oid-{next_oid}");
                        next_oid += 1;
                        json!({ "result": { "type": "object", "objectId": oid } })
                    }
                    "Runtime.getProperties" => {
                        let props: Vec<Value> = (0..10)
                            .map(|i| {
                                json!({
                                    "name": i.to_string(),
                                    "enumerable": true,
                                    "value": { "type": "object", "subtype": "node", "objectId": format!("el-{i}") }
                                })
                            })
                            .collect();
                        json!({ "result": props })
                    }
                    _ => json!({}),
                };
                let _ = msg_tx.send(json!({ "id": id, "sessionId": sid, "result": result }));
            }
        });

        let mut st = PageTelemetryState::new();
        st.init_main_frame("main-t".into(), "main-s".into());
        st.oopif_sessions
            .insert("oopif-s".to_string(), "frame-sub".to_string());
        st.frame_tree.insert(
            "frame-sub".to_string(),
            TrackedFrame {
                frame_id: "frame-sub".to_string(),
                parent_frame_id: Some("main-t".to_string()),
                name: String::new(),
                url: "https://sub.test/".to_string(),
                cdp_session_id: "oopif-s".to_string(),
                execution_context_id: Some(7),
                loader_id: None,
                attached_emitted: true,
                order: 1,
            },
        );
        let page = make_test_page(&conn, "main-t", "main-s", Arc::new(Mutex::new(st)));

        // Allocate 20 handles on `main-s` and 10 handles on `oopif-s`.
        let mut first_hid = String::new();
        for i in 0..20 {
            let v = page
                .eval_handle("document.body", &[], false, false, None, Some(2000))
                .await
                .unwrap();
            if i == 0 {
                first_hid = v["handle_id"].as_str().unwrap().to_string();
            }
        }
        page.call_on_handle(&first_hid, "function() { return this; }", &[], false, false, Some(2000))
            .await
            .unwrap();
        for _ in 0..10 {
            page.eval_handle("document.body", &[], false, false, Some("frame-sub"), Some(2000))
                .await
                .unwrap();
        }

        wire_log.lock().unwrap().clear();
        page.release_all_handles().await;

        {
            let log = wire_log.lock().unwrap();
            let individual_releases = log
                .iter()
                .filter(|c| c["method"].as_str() == Some("Runtime.releaseObject"))
                .count();
            assert_eq!(
                individual_releases, 0,
                "release_all_handles must not emit serial Runtime.releaseObject calls"
            );
            let group_releases: Vec<(&str, &str)> = log
                .iter()
                .filter(|c| c["method"].as_str() == Some("Runtime.releaseObjectGroup"))
                .map(|c| {
                    (
                        c["sessionId"].as_str().unwrap_or(""),
                        c["params"]["objectGroup"].as_str().unwrap_or(""),
                    )
                })
                .collect();
            assert_eq!(group_releases.len(), 2, "expected 1 releaseObjectGroup per session");
            assert!(group_releases.contains(&("main-s", PLAYRIGHT_REFS_OBJECT_GROUP)));
            assert!(group_releases.contains(&("oopif-s", PLAYRIGHT_REFS_OBJECT_GROUP)));
        }

        // Now verify `extract_interactive` pipelines all 10 `DOM.describeNode` calls in one burst
        // and cleans up with 1 `Runtime.releaseObjectGroup` call.
        wire_log.lock().unwrap().clear();
        let extracted = page.extract_interactive(false, 20).await.unwrap();
        assert_eq!(extracted.len(), 10);
        assert!(extracted.iter().all(|e| e.backend_node_id.is_some()));
        assert!(
            max_inflight_describe.load(Ordering::Relaxed) >= 5,
            "expected pipelined DOM.describeNode burst, max concurrent seen = {}",
            max_inflight_describe.load(Ordering::Relaxed)
        );
        {
            let log = wire_log.lock().unwrap();
            assert_eq!(
                log.iter()
                    .filter(|c| c["method"].as_str() == Some("Runtime.releaseObject"))
                    .count(),
                0
            );
            let interactive_groups: Vec<&str> = log
                .iter()
                .filter(|c| c["method"].as_str() == Some("Runtime.releaseObjectGroup"))
                .filter_map(|c| c["params"]["objectGroup"].as_str())
                .collect();
            assert_eq!(interactive_groups, vec![PLAYRIGHT_INTERACTIVE_OBJECT_GROUP]);
        }
    }
}
