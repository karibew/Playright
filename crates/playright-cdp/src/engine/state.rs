use base64::Engine as _;

use super::*;

pub(super) type TelemetryMap = Arc<RwLock<HashMap<String, Arc<Mutex<PageTelemetryState>>>>>;

pub(super) type OriginSeedMap = Arc<Mutex<HashMap<String, PendingOriginSeed>>>;

pub(super) const CDP_INTERNAL_BINDING_NAME: &str = "__playright_binding";
pub(super) const PLAYRIGHT_REFS_OBJECT_GROUP: &str = "playright-refs";
pub(super) const PLAYRIGHT_INTERACTIVE_OBJECT_GROUP: &str = "playright-interactive";

/// Polls a vector of futures concurrently without spawning tasks, so pipelined CDP calls
/// enqueue onto the pipe writer in a single burst.
pub(super) async fn join_all_futs<F, T>(futs: impl IntoIterator<Item = F>) -> Vec<T>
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
pub(super) async fn poll_telemetry_queue<T>(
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

pub(super) fn cdp_expose_binding_wrapper_js(name: &str) -> String {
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

pub(super) fn extract_url_origin(raw: &str) -> Option<String> {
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

#[derive(Debug)]
pub(super) struct AuthRequestMeta {
    pub(super) url: String,
    pub(super) method: String,
    pub(super) headers: BTreeMap<String, String>,
    pub(super) post_data: Option<Vec<u8>>,
    pub(super) post_data_incomplete: bool,
    pub(super) site_origin: Option<String>,
    pub(super) is_navigation: bool,
}

/// Context-wide emulation settings shared across all tabs and popups created in a
/// `ChromiumContext`, populated when `apply_emulation` runs on a page.
#[derive(Debug, Clone, Default)]
pub(super) struct ContextEmulationState {
    pub(super) locale: Option<String>,
    pub(super) timezone_id: Option<String>,
    pub(super) ua_override: Option<Value>,
    pub(super) color_scheme: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct PendingOriginSeed {
    pub(super) script: String,
    pub(super) registered: Vec<(String, String)>,
}

#[derive(Debug)]
pub(super) struct TrackedRequest {
    pub(super) method: String,
    pub(super) url: String,
    pub(super) resource_type: String,
    pub(super) failed_status: Option<u16>,
    pub(super) request_headers: BTreeMap<String, String>,
    pub(super) post_data: Option<String>,
    /// CDP `request.hasPostData`: the request carries a body (possibly not inlined).
    pub(super) has_post_data: bool,
    /// Frame and document (loader) that issued the request: once that document is replaced
    /// or its frame removed, Chrome may never report the end of the request.
    pub(super) frame_id: String,
    pub(super) loader_id: String,
    /// The URL a `route.continue({ url })` sent the request to. Chrome keeps reporting the
    /// original one in `responseReceived`; Playwright reports this one. A redirect, which
    /// replaces the entry, drops it: the next hop has its own URL.
    pub(super) rewritten_url: Option<String>,
    /// Stable hop identifier emitted to SDK telemetry (differs from CDP `requestId` on redirect hops).
    pub(super) active_hop_id: String,
    /// Number of redirects observed for this CDP `requestId` so far.
    pub(super) redirect_count: u32,
    /// Previous hop ID in a redirect chain, if this request was created by a 3xx redirect.
    pub(super) redirected_from_hop_id: Option<String>,
    /// URL of the frame that initiated this request, when known.
    pub(super) frame_url: Option<String>,
    /// Unix wall-clock timestamp (seconds) from `Network.requestWillBeSent.wallTime`.
    pub(super) wall_time: Option<f64>,
    /// True once `Network.requestWillBeSentExtraInfo` has been merged into `request_headers`.
    pub(super) has_request_extra_info: bool,
    /// True once `Network.responseReceivedExtraInfo` has been merged into `response_extra_headers`.
    pub(super) has_response_extra_info: bool,
    /// Authoritative wire response headers from `Network.responseReceivedExtraInfo`.
    pub(super) response_extra_headers: BTreeMap<String, String>,
    /// Prior redirect hops on this same CDP `requestId` whose `requestWillBeSentExtraInfo` had
    /// not arrived yet when `redirectResponse` fired; skip that many incoming events before
    /// attributing one to the current hop.
    pub(super) pending_skipped_request_extra: u32,
    /// Prior redirect hops on this same CDP `requestId` whose `responseReceivedExtraInfo` had
    /// not arrived yet when `redirectResponse` fired.
    pub(super) pending_skipped_response_extra: u32,
    /// True when `route.continue({ headers })` overrode this request's headers, so authoritative
    /// `Network.requestWillBeSentExtraInfo` replaces (rather than unions with) pre-route headers.
    pub(super) headers_overridden_by_route: bool,
}

/// A `Network.responseReceived(hasExtraInfo=true)` (or 4xx/5xx `loadingFinished`) waiting briefly
/// for late `Network.requestWillBeSentExtraInfo` and/or `Network.responseReceivedExtraInfo`
/// before emitting `TelemetryEventKind::HttpRequest` or `HttpFailure`.
#[derive(Debug)]
pub(super) struct PendingExtraInfoResponse {
    pub(super) cdp_session_id: String,
    pub(super) method: String,
    pub(super) url: String,
    pub(super) status: u16,
    pub(super) hop_id: String,
    pub(super) detail: NetworkDetail,
    pub(super) needs_post_data: bool,
    pub(super) is_error: bool,
    pub(super) got_request_extra: bool,
    pub(super) got_response_extra: bool,
    pub(super) pending_skipped_request_extra: u32,
    pub(super) pending_skipped_response_extra: u32,
    pub(super) headers_overridden_by_route: bool,
    pub(super) deadline: tokio::time::Instant,
}

impl PendingExtraInfoResponse {
    pub(super) fn into_telemetry_event(self) -> TelemetryEventKind {
        let request_id = (!self.hop_id.is_empty()).then_some(self.hop_id);
        if self.is_error {
            TelemetryEventKind::HttpFailure {
                method: self.method,
                url: self.url,
                status: self.status,
                body_preview: None,
                request_id,
                detail: self.detail,
            }
        } else {
            TelemetryEventKind::HttpRequest {
                method: self.method,
                url: self.url,
                status: self.status,
                request_id,
                detail: self.detail,
            }
        }
    }
}

/// A 4xx/5xx response waiting for `Network.loadingFinished` so its error body can be fetched.
#[derive(Debug)]
pub(super) struct PendingErrorBody {
    pub(super) method: String,
    pub(super) url: String,
    pub(super) status: u16,
    pub(super) hop_id: String,
    pub(super) detail: NetworkDetail,
    pub(super) has_extra_info: bool,
    pub(super) got_request_extra: bool,
    pub(super) got_response_extra: bool,
    pub(super) headers_overridden_by_route: bool,
}

pub(super) const MAX_HEADERS: usize = 100;
pub(super) const MAX_HEADER_VALUE: usize = 4096;
pub(super) const MAX_POST_DATA: usize = 64 * 1024;

/// A CDP headers object as a bounded, lower-cased map.
pub(super) fn cap_headers(v: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(obj) = v.as_object() {
        for (k, val) in obj.iter().take(MAX_HEADERS) {
            let text = val.as_str().map(ToString::to_string).unwrap_or_else(|| val.to_string());
            out.insert(k.to_ascii_lowercase(), text.chars().take(MAX_HEADER_VALUE).collect());
        }
    }
    out
}

pub(super) fn cap_post_data(s: &str) -> String {
    if s.len() <= MAX_POST_DATA {
        return s.to_string();
    }
    let mut end = MAX_POST_DATA;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Wait window for late `*ExtraInfo` CDP events on `hasExtraInfo: true` responses before
/// emitting `HttpRequest` / `HttpFailure` with `request_headers_complete: Some(false)`.
pub(super) const PENDING_EXTRA_INFO_TIMEOUT: Duration = Duration::from_millis(400);
/// Cap on expired `PendingExtraInfoResponse` entries retained for late `requestWillBeSentExtraInfo`.
pub(super) const RECENTLY_EXPIRED_EXTRA_INFO_MAX: usize = 128;
/// TTL for `recently_expired_extra_info` entries so stale IDs cannot match recycled requests.
pub(super) const RECENTLY_EXPIRED_EXTRA_INFO_TTL: Duration = Duration::from_secs(5);
/// Cap on early default execution contexts waiting for their frame to enter `frame_tree`.
pub(super) const PENDING_DEFAULT_CONTEXTS_MAX: usize = 256;

/// Metadata retained briefly after a `PendingExtraInfoResponse` expires without
/// `requestWillBeSentExtraInfo`, so a late arrival still emits `RequestHeadersUpdated`.
#[derive(Debug)]
pub(super) struct RecentlyExpiredExtraInfo {
    pub(super) hop_id: String,
    pub(super) headers_overridden_by_route: bool,
    pub(super) request_headers: BTreeMap<String, String>,
    pub(super) pending_skipped_request_extra: u32,
    pub(super) expires_at: tokio::time::Instant,
}

/// Most `requestWillBeSentExtraInfo` header sets kept for a request not seen yet.
pub(super) const EARLY_HEADERS_MAX: usize = 256;

/// Live metadata for one frame tracked by `PageTelemetryState` (main frame, same-origin
/// subframe, or out-of-process cross-origin iframe).
#[derive(Debug, Clone)]
pub(super) struct TrackedFrame {
    pub(super) frame_id: String,
    pub(super) parent_frame_id: Option<String>,
    pub(super) name: String,
    pub(super) url: String,
    /// CDP flattened session owning this frame (main page session or OOPIF session).
    pub(super) cdp_session_id: String,
    /// Default main-world execution context ID inside `cdp_session_id`.
    pub(super) execution_context_id: Option<i64>,
    /// Latest committed CDP `loaderId` for this frame.
    pub(super) loader_id: Option<String>,
    /// Whether `TelemetryEventKind::FrameAttached` has already been emitted for this frame.
    pub(super) attached_emitted: bool,
    /// Monotonic insertion order for stable `page.frames()` ordering.
    pub(super) order: u64,
}

#[derive(Debug)]
pub(super) struct PageTelemetryState {
    pub(super) in_flight: HashMap<String, TrackedRequest>,
    /// CDP requestIds intentionally ignored (`data:` URLs, automatic browser `/favicon.ico` probes)
    /// so their subsequent `responseReceived` / `loadingFinished` / `loadingFailed` stay silent.
    pub(super) ignored_requests: HashSet<String>,
    pub(super) ignored_requests_order: VecDeque<String>,
    pub(super) pending_error_bodies: HashMap<String, PendingErrorBody>,
    /// `requestWillBeSentExtraInfo` headers that arrived before their `requestWillBeSent`.
    pub(super) early_request_headers: HashMap<String, BTreeMap<String, String>>,
    /// Arrival order of `early_request_headers` keys (may hold keys already removed).
    pub(super) early_order: VecDeque<String>,
    /// `responseReceivedExtraInfo` headers that arrived before their `requestWillBeSent` / `responseReceived`.
    pub(super) early_response_headers: HashMap<String, BTreeMap<String, String>>,
    pub(super) early_response_order: VecDeque<String>,
    /// Responses with `hasExtraInfo: true` waiting briefly for late `*ExtraInfo` CDP events.
    pub(super) pending_extra_info: HashMap<String, PendingExtraInfoResponse>,
    pub(super) pending_extra_info_order: VecDeque<String>,
    /// Recently expired `pending_extra_info` entries that emitted without `requestWillBeSentExtraInfo`,
    /// bounded to `RECENTLY_EXPIRED_EXTRA_INFO_MAX`, so late arrivals still emit `RequestHeadersUpdated`.
    pub(super) recently_expired_extra_info: HashMap<String, RecentlyExpiredExtraInfo>,
    pub(super) recently_expired_extra_info_order: VecDeque<String>,
    pub(super) events_tx: broadcast::Sender<EngineRawEvent>,
    pub(super) intercept_queue: VecDeque<InterceptedRequestPayload>,
    pub(super) intercept_notify: Arc<Notify>,
    /// Originating flattened CDP `sessionId` for each paused `Fetch.requestPaused` `intercept_id`,
    /// so OOPIF intercepts resolve on the OOPIF session rather than the main frame session.
    pub(super) intercept_sessions: HashMap<String, String>,
    /// `Network` request id of each paused request (by its `Fetch` request id) not yet
    /// resolved, to tie a `route.continue({ url })` to the request reported later.
    pub(super) intercept_network_ids: HashMap<String, String>,
    /// `route.continue({ url })` rewrites of requests Chrome has not reported yet, by
    /// `Network` request id.
    pub(super) early_rewrites: HashMap<String, String>,
    /// `route.continue({ headers })` markers for requests Chrome has not reported yet, by
    /// `Network` request id.
    pub(super) early_header_overrides: HashSet<String>,
    pub(super) intercept_dialogs: bool,
    pub(super) next_dialog_id: u64,
    /// Pending intercepted JS dialogs `(dialog_id, originating_cdp_session_id)` in FIFO order across frames.
    pub(super) pending_dialogs: VecDeque<(String, String)>,
    pub(super) dialog_queue: VecDeque<InterceptedDialogPayload>,
    pub(super) dialog_notify: Arc<Notify>,
    pub(super) intercept_file_chooser: bool,
    pub(super) next_file_chooser_id: u64,
    pub(super) file_choosers: HashMap<String, (String, Option<i64>)>,
    pub(super) file_chooser_order: VecDeque<String>,
    pub(super) file_chooser_queue: VecDeque<InterceptedFileChooserPayload>,
    pub(super) file_chooser_notify: Arc<Notify>,
    pub(super) file_chooser_op_lock: Arc<Mutex<()>>,
    pub(super) exposed_bindings: HashSet<String>,
    pub(super) cdp_binding_installed: bool,
    pub(super) next_binding_call_id: u64,
    pub(super) pending_bindings: HashMap<String, (String, i64, u64)>,
    pub(super) pending_binding_order: VecDeque<String>,
    pub(super) binding_queue: VecDeque<ExposedBindingCallPayload>,
    pub(super) binding_notify: Arc<Notify>,
    /// Active dedicated WebWorkers attached to this page via `Target.setAutoAttach`.
    pub(super) workers: Vec<WorkerTargetInfo>,
    /// Cached CDP flattened session IDs for attached service workers (`targetId -> sessionId`).
    pub(super) service_worker_sessions: HashMap<String, String>,
    pub(super) origin_seeds: Option<OriginSeedMap>,
    /// Emulated media state (media type, color scheme, reduced motion, forced colors, contrast)
    /// currently in force.
    pub(super) media_emulation: MediaEmulation,
    /// Ids of the frames of this page (the target id is the main frame's), to route a download
    /// reported by the browser to the page that started it.
    pub(super) frames: HashSet<String>,
    /// The browser context this page lives in, for the download directory.
    pub(super) browser_context_id: String,
    /// True when this page belongs to Chromium's default browser context (`launchPersistentContext`
    /// or discovered default context on `connectOverCDP`).
    pub(super) is_default_context: bool,
    /// HTTP Basic/Digest credentials configured on the context, if any.
    pub(super) http_credentials: Option<HttpCredentialsSpec>,
    /// Per-context HTTP/SOCKS proxy credentials `(username, password)`, if any.
    pub(super) proxy_credentials: Option<Arc<(String, String)>>,
    /// Per-context proxy configuration (server/bypass/credentials) for zero-`HttpAuthCache` HTTP Basic replay.
    pub(super) proxy_spec: Option<Arc<ProxySpec>>,
    /// `Fetch.authRequired` request IDs we already supplied credentials for, prefixed by
    /// `"proxy:"` or `"server:"` so a single request traversing both a 407 proxy and a 401
    /// origin answers each challenge once without infinite loops.
    pub(super) attempted_auth_requests: HashSet<String>,
    /// Arrival order for `attempted_auth_requests`, to bound memory if `Fetch.RequestId` differs from `Network.RequestId`.
    pub(super) attempted_auth_order: VecDeque<String>,
    /// Pending `Response`-stage `401` pauses (`fetch_request_id -> ReplayRequest`) queued by
    /// `Fetch.authRequired` (`source == "Server"`, `scheme == "basic"`) to replay without
    /// populating Chromium's `net::HttpAuthCache`.
    pub(super) pending_basic_auth_response_retry: HashMap<String, basic_auth_replay::ReplayRequest>,
    pub(super) pending_basic_auth_response_retry_order: VecDeque<String>,
    /// `Fetch.requestPaused` (`Request` stage) metadata captured when `http_credentials` is active
    /// in default `send: 'unauthorized'` mode.
    pub(super) auth_request_meta: HashMap<String, AuthRequestMeta>,
    pub(super) auth_request_meta_order: VecDeque<String>,
    /// Whether `page.route()` / `context.route()` has active user patterns on this page.
    pub(super) has_user_routes: bool,
    /// Active user `page.route()` / `context.route()` URL patterns so `set_http_credentials`
    /// can recompute `Fetch.enable` without losing user routes.
    pub(super) user_route_patterns: Vec<String>,
    /// Paused intercept headers that received origin-scoped `send: 'always'` Basic `Authorization`,
    /// preserved across `RouteResolution::Continue` when the caller omits `headers`.
    pub(super) pending_auth_intercept_headers: HashMap<String, BTreeMap<String, String>>,
    /// Emulation settings propagated to newly attached dedicated Web Workers.
    pub(super) worker_ua_override: Option<Value>,
    pub(super) worker_locale: Option<String>,
    pub(super) worker_timezone: Option<String>,
    /// Main frame target ID and main CDP session ID of this page.
    pub(super) main_frame_id: String,
    pub(super) main_cdp_session_id: String,
    /// Live frame tree indexed by CDP `frameId` (includes OOPIFs).
    pub(super) frame_tree: HashMap<String, TrackedFrame>,
    pub(super) frame_order_seq: u64,
    /// Default main-world execution contexts (`frame_id -> (cdp_session_id, ctx_id)`) that
    /// arrived before `frame_tree` registered the frame, bounded to `PENDING_DEFAULT_CONTEXTS_MAX`.
    pub(super) pending_default_contexts: HashMap<String, (String, i64)>,
    pub(super) pending_default_contexts_order: VecDeque<String>,
    /// Attached OOPIF flattened sessions (`cdp_session_id -> root frame_id`).
    pub(super) oopif_sessions: HashMap<String, String>,
    /// Per-frame `"playright"` isolated world execution contexts.
    pub(super) isolated_worlds: crate::isolated_world::IsolatedWorldState,
    /// Whether JavaScript execution is enabled for this page (propagated to OOPIFs).
    pub(super) javascript_enabled: bool,
    /// Current `Fetch.enable` parameters when user routes or HTTP auth interception are active,
    /// propagated automatically to newly attached OOPIFs.
    pub(super) active_fetch_params: Option<Value>,
    /// Shared context-level init scripts, extra headers, offline state, and geolocation, plus
    /// page-level init scripts & emulation flags so OOPIFs inherit complete configuration.
    pub(super) context_init_scripts: Option<Arc<Mutex<Vec<String>>>>,
    pub(super) page_init_scripts: Vec<String>,
    pub(super) context_extra_headers: Option<Arc<Mutex<BTreeMap<String, String>>>>,
    pub(super) page_extra_headers: BTreeMap<String, String>,
    pub(super) context_offline: Option<Arc<AtomicBool>>,
    pub(super) context_geolocation: Option<Arc<Mutex<Option<GeolocationSpec>>>>,
    pub(super) has_touch: bool,
    pub(super) ignore_https_errors: bool,
    pub(super) user_agent: Option<String>,
    pub(super) bypass_csp: bool,
    pub(super) block_service_workers: bool,
}

impl crate::isolated_world::HasIsolatedWorldState for PageTelemetryState {
    fn isolated_worlds(&self) -> &crate::isolated_world::IsolatedWorldState {
        &self.isolated_worlds
    }

    fn isolated_worlds_mut(&mut self) -> &mut crate::isolated_world::IsolatedWorldState {
        &mut self.isolated_worlds
    }
}

/// Where a browser context's downloads are stored: private to the daemon, removed when the
/// context is disposed (never the user's Downloads folder).
pub(super) fn download_dir(browser_context_id: &str) -> PathBuf {
    let segment = if browser_context_id.is_empty() {
        "default"
    } else {
        browser_context_id
    };
    download_root().join(segment)
}

/// Inserts `"browserContextId"` into a CDP command parameter object only for non-default
/// browser contexts (passing `""` or the default context ID causes CDP `-32602` on several
/// browser-level commands).
pub(super) fn maybe_insert_bctx(params: &mut Value, browser_context_id: &str, is_default: bool) {
    if !is_default && !browser_context_id.is_empty() {
        params["browserContextId"] = json!(browser_context_id);
    }
}

pub(super) fn download_root() -> PathBuf {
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
    pub(super) fn forget_requests_of_gone_documents(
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
        if main_frame && current_loader.is_some() {
            self.recently_expired_extra_info.clear();
            self.recently_expired_extra_info_order.clear();
        }
        for id in gone {
            self.in_flight.remove(&id);
            self.early_request_headers.remove(&id);
            self.early_response_headers.remove(&id);
            self.recently_expired_extra_info.remove(&id);
            self.attempted_auth_requests.remove(&id);
            if let Some(pending) = self.pending_extra_info.remove(&id) {
                let _ = self.events_tx.send(EngineRawEvent::Telemetry(
                    pending.into_telemetry_event(),
                ));
            }
            if let Some(err) = self.pending_error_bodies.remove(&id) {
                let _ = self.events_tx.send(EngineRawEvent::Telemetry(TelemetryEventKind::HttpFailure {
                    method: err.method,
                    url: err.url,
                    status: err.status,
                    body_preview: None,
                    request_id: Some(err.hop_id),
                    detail: err.detail,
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
    pub(super) fn settle_intercept(&mut self, intercept_id: &str, url: Option<&str>) {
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

    pub(super) fn mark_intercept_headers_overridden(&mut self, intercept_id: &str) {
        let Some(network_id) = self.intercept_network_ids.get(intercept_id).cloned() else {
            return;
        };
        if let Some(req) = self.in_flight.get_mut(&network_id) {
            req.headers_overridden_by_route = true;
        } else if self.early_header_overrides.len() < EARLY_HEADERS_MAX {
            self.early_header_overrides.insert(network_id);
        }
    }

    pub(super) fn take_early_header_override(&mut self, req_id: &str, redirect: bool) -> bool {
        self.early_header_overrides.remove(req_id) && !redirect
    }

    /// The rewrite settled for `req_id` before Chrome reported it, now that it does. A redirect
    /// hop has its own URL: the rewrite (of the previous hop) is dropped.
    pub(super) fn take_early_rewrite(&mut self, req_id: &str, redirect: bool) -> Option<String> {
        self.early_rewrites.remove(req_id).filter(|_| !redirect)
    }

    /// Keeps the headers of a request not seen yet. Bounded: when full, the oldest arrival goes
    /// (its request never showed up).
    pub(super) fn stash_early_headers(&mut self, req_id: String, headers: BTreeMap<String, String>) {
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

    pub(super) fn stash_early_response_headers(
        &mut self,
        req_id: String,
        headers: BTreeMap<String, String>,
    ) {
        if !self.early_response_headers.contains_key(&req_id) {
            while self.early_response_headers.len() >= EARLY_HEADERS_MAX {
                match self.early_response_order.pop_front() {
                    Some(old) => {
                        self.early_response_headers.remove(&old);
                    }
                    None => break,
                }
            }
            self.early_response_order.push_back(req_id.clone());
            if self.early_response_order.len() > EARLY_HEADERS_MAX * 4 {
                let live: HashSet<String> = self.early_response_headers.keys().cloned().collect();
                self.early_response_order.retain(|k| live.contains(k));
            }
        }
        self.early_response_headers.entry(req_id).or_default().extend(headers);
    }

    fn restore_skipped_extra_counts(&mut self, req_id: &str, entry: &PendingExtraInfoResponse) {
        if entry.pending_skipped_request_extra == 0 && entry.pending_skipped_response_extra == 0 {
            return;
        }
        if let Some(req) = self.in_flight.get_mut(req_id) {
            req.pending_skipped_request_extra = req
                .pending_skipped_request_extra
                .saturating_add(entry.pending_skipped_request_extra);
            req.pending_skipped_response_extra = req
                .pending_skipped_response_extra
                .saturating_add(entry.pending_skipped_response_extra);
        }
    }

    pub(super) fn prune_expired_recently_expired_extra_info(
        &mut self,
        now: tokio::time::Instant,
    ) {
        if self.recently_expired_extra_info.is_empty() {
            return;
        }
        self.recently_expired_extra_info
            .retain(|_, entry| entry.expires_at > now);
        if self.recently_expired_extra_info.is_empty() {
            self.recently_expired_extra_info_order.clear();
        } else if self.recently_expired_extra_info_order.len()
            > RECENTLY_EXPIRED_EXTRA_INFO_MAX * 4
        {
            let live = &self.recently_expired_extra_info;
            self.recently_expired_extra_info_order
                .retain(|k| live.contains_key(k));
        }
    }

    fn record_expired_extra_info(&mut self, req_id: &str, entry: &mut PendingExtraInfoResponse) {
        if entry.got_request_extra {
            return;
        }
        entry
            .detail
            .extra
            .get_or_insert_with(Default::default)
            .request_headers_complete = Some(false);
        if req_id.is_empty() || entry.hop_id.is_empty() {
            return;
        }
        let now = tokio::time::Instant::now();
        self.prune_expired_recently_expired_extra_info(now);
        if !self.recently_expired_extra_info.contains_key(req_id) {
            while self.recently_expired_extra_info.len() >= RECENTLY_EXPIRED_EXTRA_INFO_MAX {
                match self.recently_expired_extra_info_order.pop_front() {
                    Some(old) => {
                        self.recently_expired_extra_info.remove(&old);
                    }
                    None => break,
                }
            }
            self.recently_expired_extra_info_order
                .push_back(req_id.to_string());
            if self.recently_expired_extra_info_order.len() > RECENTLY_EXPIRED_EXTRA_INFO_MAX * 4 {
                let live: HashSet<String> =
                    self.recently_expired_extra_info.keys().cloned().collect();
                self.recently_expired_extra_info_order
                    .retain(|k| live.contains(k));
            }
        }
        self.recently_expired_extra_info.insert(
            req_id.to_string(),
            RecentlyExpiredExtraInfo {
                hop_id: entry.hop_id.clone(),
                headers_overridden_by_route: entry.headers_overridden_by_route,
                request_headers: entry.detail.request_headers.clone(),
                pending_skipped_request_extra: entry.pending_skipped_request_extra,
                expires_at: now + RECENTLY_EXPIRED_EXTRA_INFO_TTL,
            },
        );
    }

    /// Stores a `hasExtraInfo: true` response waiting for late `*ExtraInfo` events.
    /// Bounded to `EARLY_HEADERS_MAX`; returns any evicted oldest entry so the caller can flush it.
    pub(super) fn stash_pending_extra_info(
        &mut self,
        req_id: String,
        entry: PendingExtraInfoResponse,
    ) -> Option<(String, PendingExtraInfoResponse)> {
        let mut evicted = None;
        if !self.pending_extra_info.contains_key(&req_id) {
            while self.pending_extra_info.len() >= EARLY_HEADERS_MAX {
                match self.pending_extra_info_order.pop_front() {
                    Some(old_id) => {
                        if let Some(mut old_entry) = self.pending_extra_info.remove(&old_id) {
                            self.restore_skipped_extra_counts(&old_id, &old_entry);
                            self.record_expired_extra_info(&old_id, &mut old_entry);
                            evicted = Some((old_id, old_entry));
                            break;
                        }
                    }
                    None => break,
                }
            }
            self.pending_extra_info_order.push_back(req_id.clone());
            if self.pending_extra_info_order.len() > EARLY_HEADERS_MAX * 4 {
                let live: HashSet<String> = self.pending_extra_info.keys().cloned().collect();
                self.pending_extra_info_order.retain(|k| live.contains(k));
            }
        }
        if let Some(replaced) = self.pending_extra_info.insert(req_id.clone(), entry) {
            self.restore_skipped_extra_counts(&req_id, &replaced);
        }
        evicted
    }

    pub(super) fn next_pending_extra_info_deadline(&self) -> Option<tokio::time::Instant> {
        self.pending_extra_info.values().map(|e| e.deadline).min()
    }

    pub(super) fn take_expired_pending_extra_info(
        &mut self,
        now: tokio::time::Instant,
    ) -> Vec<(String, PendingExtraInfoResponse)> {
        let expired_ids: Vec<String> = self
            .pending_extra_info
            .iter()
            .filter(|(_, e)| e.deadline <= now)
            .map(|(k, _)| k.clone())
            .collect();
        let mut out = Vec::with_capacity(expired_ids.len());
        for id in expired_ids {
            if let Some(mut entry) = self.pending_extra_info.remove(&id) {
                self.restore_skipped_extra_counts(&id, &entry);
                self.record_expired_extra_info(&id, &mut entry);
                out.push((id, entry));
            }
        }
        out
    }

    pub(super) fn stash_pending_default_context(
        &mut self,
        frame_id: String,
        cdp_session_id: String,
        ctx_id: i64,
    ) {
        if frame_id.is_empty() {
            return;
        }
        if !self.pending_default_contexts.contains_key(&frame_id) {
            while self.pending_default_contexts.len() >= PENDING_DEFAULT_CONTEXTS_MAX {
                match self.pending_default_contexts_order.pop_front() {
                    Some(old) => {
                        self.pending_default_contexts.remove(&old);
                    }
                    None => break,
                }
            }
            self.pending_default_contexts_order
                .push_back(frame_id.clone());
            if self.pending_default_contexts_order.len() > PENDING_DEFAULT_CONTEXTS_MAX * 4 {
                let live: HashSet<String> = self.pending_default_contexts.keys().cloned().collect();
                self.pending_default_contexts_order
                    .retain(|k| live.contains(k));
            }
        }
        self.pending_default_contexts
            .insert(frame_id, (cdp_session_id, ctx_id));
    }

    pub(super) fn take_pending_default_context(
        &mut self,
        frame_id: &str,
        cdp_session_id: &str,
    ) -> Option<i64> {
        let matches = self
            .pending_default_contexts
            .get(frame_id)
            .is_some_and(|(stored_sid, _)| stored_sid == cdp_session_id);
        if matches {
            self.pending_default_contexts
                .remove(frame_id)
                .map(|(_, ctx_id)| ctx_id)
        } else {
            None
        }
    }

    pub(super) fn mark_ignored_request(&mut self, req_id: String) {
        if req_id.is_empty() || self.ignored_requests.contains(&req_id) {
            return;
        }
        while self.ignored_requests.len() >= EARLY_HEADERS_MAX {
            match self.ignored_requests_order.pop_front() {
                Some(old) => {
                    self.ignored_requests.remove(&old);
                }
                None => break,
            }
        }
        self.ignored_requests.insert(req_id.clone());
        self.ignored_requests_order.push_back(req_id);
        if self.ignored_requests_order.len() > EARLY_HEADERS_MAX * 4 {
            let live: HashSet<String> = self.ignored_requests.iter().cloned().collect();
            self.ignored_requests_order.retain(|k| live.contains(k));
        }
    }

    pub(super) fn new() -> Self {
        let (events_tx, _) = broadcast::channel(512);
        Self {
            in_flight: HashMap::new(),
            ignored_requests: HashSet::new(),
            ignored_requests_order: VecDeque::new(),
            pending_error_bodies: HashMap::new(),
            early_request_headers: HashMap::new(),
            early_order: VecDeque::new(),
            early_response_headers: HashMap::new(),
            early_response_order: VecDeque::new(),
            pending_extra_info: HashMap::new(),
            pending_extra_info_order: VecDeque::new(),
            recently_expired_extra_info: HashMap::new(),
            recently_expired_extra_info_order: VecDeque::new(),
            events_tx,
            intercept_queue: VecDeque::new(),
            intercept_notify: Arc::new(Notify::new()),
            intercept_sessions: HashMap::new(),
            intercept_network_ids: HashMap::new(),
            early_rewrites: HashMap::new(),
            early_header_overrides: HashSet::new(),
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
            is_default_context: false,
            http_credentials: None,
            proxy_credentials: None,
            proxy_spec: None,
            attempted_auth_requests: HashSet::new(),
            attempted_auth_order: VecDeque::new(),
            pending_basic_auth_response_retry: HashMap::new(),
            pending_basic_auth_response_retry_order: VecDeque::new(),
            auth_request_meta: HashMap::new(),
            auth_request_meta_order: VecDeque::new(),
            has_user_routes: false,
            user_route_patterns: Vec::new(),
            pending_auth_intercept_headers: HashMap::new(),
            worker_ua_override: None,
            worker_locale: None,
            worker_timezone: None,
            main_frame_id: String::new(),
            main_cdp_session_id: String::new(),
            frame_tree: HashMap::new(),
            frame_order_seq: 1,
            pending_default_contexts: HashMap::new(),
            pending_default_contexts_order: VecDeque::new(),
            oopif_sessions: HashMap::new(),
            isolated_worlds: crate::isolated_world::IsolatedWorldState::default(),
            javascript_enabled: true,
            active_fetch_params: None,
            context_init_scripts: None,
            page_init_scripts: Vec::new(),
            context_extra_headers: None,
            page_extra_headers: BTreeMap::new(),
            context_offline: None,
            context_geolocation: None,
            has_touch: false,
            ignore_https_errors: false,
            user_agent: None,
            bypass_csp: false,
            block_service_workers: false,
        }
    }

    pub(super) fn init_main_frame(&mut self, frame_id: String, cdp_session_id: String) {
        self.frames.insert(frame_id.clone());
        self.main_frame_id = frame_id.clone();
        self.main_cdp_session_id = cdp_session_id.clone();
        let pending_ctx = self.take_pending_default_context(&frame_id, &cdp_session_id);
        self.frame_tree.insert(
            frame_id.clone(),
            TrackedFrame {
                frame_id,
                parent_frame_id: None,
                name: String::new(),
                url: "about:blank".to_string(),
                cdp_session_id,
                execution_context_id: pending_ctx,
                loader_id: None,
                attached_emitted: true,
                order: 0,
            },
        );
    }

    pub(super) fn next_frame_order(&mut self) -> u64 {
        let ord = self.frame_order_seq;
        self.frame_order_seq = self.frame_order_seq.saturating_add(1);
        ord
    }

    /// Removes `frame_id` and any descendants from `frame_tree`, returning all removed IDs.
    pub(super) fn remove_frame_subtree(&mut self, root_id: &str) -> Vec<String> {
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
        if root_id != self.main_frame_id {
            self.pending_default_contexts.remove(root_id);
        }
        for id in &removed {
            self.pending_default_contexts.remove(id);
        }
        self.isolated_worlds.on_frames_removed(&removed);
        removed
    }

    /// Snapshot of all live frames in DFS pre-order (main frame first).
    pub(super) fn snapshot_frames(&self) -> Vec<FrameInfo> {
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

pub(super) fn origins_match(expected: &str, actual: &str) -> bool {
    match (extract_url_origin(expected), extract_url_origin(actual)) {
        (Some(a), Some(b)) => a == b,
        _ => expected.trim().trim_end_matches('/').eq_ignore_ascii_case(actual.trim().trim_end_matches('/')),
    }
}

pub(super) fn basic_auth_header(username: &str, password: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
    format!("Basic {encoded}")
}

pub(super) fn merge_always_auth_headers(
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

pub(super) fn merge_extra_headers(
    context_headers: &BTreeMap<String, String>,
    page_headers: &BTreeMap<String, String>,
    http_credentials: Option<&HttpCredentialsSpec>,
) -> BTreeMap<String, String> {
    let mut merged = context_headers.clone();
    for (k, v) in page_headers {
        let existing_keys: Vec<String> = merged
            .keys()
            .filter(|ek| ek.eq_ignore_ascii_case(k))
            .cloned()
            .collect();
        for ek in existing_keys {
            merged.remove(&ek);
        }
        merged.insert(k.clone(), v.clone());
    }
    merge_always_auth_headers(&merged, http_credentials)
}

/// Linear-time matcher for CDP `Fetch.RequestPattern.urlPattern` (`*` matches any sequence of
/// characters, `?` matches any single character, `\` escapes the next character; empty matches all).
pub(super) fn cdp_url_pattern_matches(pattern: &str, url: &str) -> bool {
    if pattern.is_empty() || pattern == "*" {
        return true;
    }
    let p: Vec<char> = pattern.chars().collect();
    let s: Vec<char> = url.chars().collect();
    let (mut pi, mut si) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_si = 0usize;

    while si < s.len() {
        if pi < p.len() && p[pi] == '\\' && pi + 1 < p.len() {
            if p[pi + 1] == s[si] {
                pi += 2;
                si += 1;
                continue;
            }
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_si = si;
            pi += 1;
            continue;
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
            continue;
        }

        if let Some(sp) = star_pi {
            star_si += 1;
            si = star_si;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

pub(super) fn auth_origin_url_pattern(creds: &HttpCredentialsSpec) -> Option<String> {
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

pub(super) fn extract_proxy_credentials(
    proxy: Option<&ProxySpec>,
) -> Option<Arc<(String, String)>> {
    let p = proxy?;
    if p.username.is_some() || p.password.is_some() {
        Some(Arc::new((
            p.username.clone().unwrap_or_default(),
            p.password.clone().unwrap_or_default(),
        )))
    } else {
        None
    }
}

pub(super) fn format_cdp_proxy_bypass_list(bypass: &str) -> String {
    bypass
        .split([',', ';'])
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| {
            if t.starts_with('.') {
                format!("*{t}")
            } else {
                t.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

pub(super) fn auth_challenge_response_url_pattern(creds: &HttpCredentialsSpec) -> Option<String> {
    if creds.send.as_deref() == Some("always") {
        return None;
    }
    match creds.origin.as_deref() {
        Some(origin) => {
            let normalized = extract_url_origin(origin)
                .unwrap_or_else(|| origin.trim().trim_end_matches('/').to_string());
            if normalized.is_empty() {
                Some("*".to_string())
            } else {
                Some(format!("{normalized}*"))
            }
        }
        None => Some("*".to_string()),
    }
}

pub(super) fn compute_fetch_enable_params(
    user_patterns: &[String],
    http_credentials: Option<&HttpCredentialsSpec>,
    has_proxy_auth: bool,
) -> Option<Value> {
    let need_auth = http_credentials.is_some() || has_proxy_auth;
    let resp_pattern = http_credentials.and_then(auth_challenge_response_url_pattern);

    if user_patterns.is_empty() {
        if !need_auth {
            return None;
        }
        let req_pattern = if !has_proxy_auth {
            http_credentials
                .and_then(auth_origin_url_pattern)
                .or_else(|| {
                    http_credentials.and_then(|c| {
                        c.origin.as_deref().and_then(|o| {
                            let norm = extract_url_origin(o)
                                .unwrap_or_else(|| o.trim().trim_end_matches('/').to_string());
                            (!norm.is_empty()).then(|| format!("{norm}*"))
                        })
                    })
                })
                .unwrap_or_else(|| "*".to_string())
        } else {
            "*".to_string()
        };
        let mut patterns = vec![json!({ "urlPattern": req_pattern, "requestStage": "Request" })];
        if let Some(rp) = resp_pattern {
            patterns.push(json!({ "urlPattern": rp, "requestStage": "Response" }));
        }
        return Some(json!({
            "handleAuthRequests": true,
            "patterns": patterns,
        }));
    }

    let mut merged = user_patterns.to_vec();
    if has_proxy_auth {
        if !merged.iter().any(|p| p == "*") {
            merged.push("*".to_string());
        }
    } else if let Some(auth_pattern) = http_credentials
        .and_then(auth_origin_url_pattern)
        .or_else(|| http_credentials.and_then(auth_challenge_response_url_pattern))
    {
        if !merged.iter().any(|p| p == &auth_pattern || p == "*") {
            merged.push(auth_pattern);
        }
    }
    let mut cdp_patterns: Vec<Value> = merged
        .into_iter()
        .map(|p| json!({ "urlPattern": p, "requestStage": "Request" }))
        .collect();
    if cdp_patterns.is_empty() && need_auth {
        cdp_patterns.push(json!({ "urlPattern": "*", "requestStage": "Request" }));
    }
    if let Some(rp) = resp_pattern {
        cdp_patterns.push(json!({ "urlPattern": rp, "requestStage": "Response" }));
    }
    Some(json!({
        "patterns": cdp_patterns,
        "handleAuthRequests": need_auth,
    }))
}

#[cfg(test)]
pub(super) fn fetch_enable_params_for_auth(creds: &HttpCredentialsSpec) -> Value {
    compute_fetch_enable_params(&[], Some(creds), false).expect("auth fetch params")
}

pub(super) static SETTLE_GLOB_CACHE: CachedPatternMatcher<Arc<GlobSetMatcher>> = CachedPatternMatcher::new();

pub(super) fn build_ignore_globset(patterns: &[String]) -> Arc<GlobSetMatcher> {
    Arc::new(GlobSetMatcher::from_patterns_lossy(patterns))
}

