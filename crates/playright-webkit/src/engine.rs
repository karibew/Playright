use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use playright_engine::dom_js::{
    build_extract_interactive_stub_js, dom_helpers_install_js, rebound_role_for_lost_node,
    DOM_HELPERS_VERSION, PLAYRIGHT_WORLD_BOOTSTRAP_JS, SELECT_OPTIONS_FN_JS,
};
use playright_engine::locator_js::{
    build_assert_locator_js, build_query_chain_all_js, build_query_chain_first_js,
    build_query_locator_js, build_query_selector_js, build_query_selector_on_this_fn,
    build_resolve_strict_locator_js, EXTRACT_RESILIENT_SELECTOR_STUB_FN_JS,
    LOCATOR_RUNTIME_INSTALL_JS, LOCATOR_RUNTIME_SENTINEL,
};
use playright_engine::process_mem::{snapshot_webkit_xpc_pids, webkit_footprint_bytes_async};
use playright_engine::{
    shared as engine_shared, ActionPointResult, AssertionOutcome, BorrowedRgbaFrame,
    BorrowedRgbaVisitor, BrowserEngine, CachedPatternMatcher, CaptureOptions, CapturedFrame,
    ContextOptions, CookieRecord, EngineCapabilities, EngineContext, EngineError, EngineHealth,
    EnginePage, EngineRawEvent, GlobSetMatcher, HitGuard, HitTarget, InteractiveElementRaw,
    LifecycleState, LocatorMode, MediaEmulationState, NavigationOutcome, NavigationSignal,
    NavigationSignals, SettleStateSnapshot, BLOCK_SERVICE_WORKERS_INIT_SCRIPT,
};
use playright_protocol::{
    EngineKind, ErrorCode, ExposedBindingCallPayload, FrameInfo, HandleArg, HandlePropertyEntry,
    InterceptedDialogPayload, InterceptedRequestPayload, LocatorAssertionKind, LocatorChain,
    LocatorQueryKind, MouseButton, PageAssertionKind, RemoteHandleDescriptor, RouteResolution,
    SelectOptionSpec, ServiceWorkersPolicy, TelemetryEventKind, ViewportConfig,
};
use serde_json::{json, Value};
use tokio::sync::{broadcast, Mutex};

use crate::proxy::ContextProxy;
use crate::resolve_webkit_helper_binary;
use crate::shm::ShmRingReader;
use crate::transport::{PageEventDispatch, PageRouteSink, WebKitTransport};

static WK_SETTLE_GLOB_CACHE: CachedPatternMatcher<Arc<GlobSetMatcher>> = CachedPatternMatcher::new();
static ACTIONABILITY_PROBE_GEN: AtomicU64 = AtomicU64::new(1);

fn parse_webkit_version_plist(raw: &str) -> Option<String> {
    fn extract_key<'a>(raw: &'a str, key: &str) -> Option<&'a str> {
        let needle = format!("<key>{key}</key>");
        let pos = raw.find(&needle)?;
        let rest = &raw[pos + needle.len()..];
        let s = rest.find("<string>")?;
        let after = &rest[s + 8..];
        let e = after.find("</string>")?;
        let candidate = after[..e].trim();
        (!candidate.is_empty()).then_some(candidate)
    }

    if let Some(short) = extract_key(raw, "CFBundleShortVersionString") {
        if short.contains('.') {
            return Some(short.to_string());
        }
        if let Some(full) = extract_key(raw, "CFBundleVersion") {
            if full.contains('.') {
                return Some(full.to_string());
            }
        }
        return Some(format!("{short}.0"));
    }
    if let Some(full) = extract_key(raw, "CFBundleVersion") {
        return Some(if full.contains('.') {
            full.to_string()
        } else {
            format!("{full}.0")
        });
    }
    None
}

fn validate_user_agent(ua: &str) -> Result<(), EngineError> {
    if ua.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            "invalid userAgent: must not contain CR, LF, or NUL characters".to_string(),
            false,
        ));
    }
    Ok(())
}

fn build_ignore_globset(patterns: &[String]) -> Arc<GlobSetMatcher> {
    Arc::new(GlobSetMatcher::from_patterns_lossy(patterns))
}

/// Decodes a WebKit helper `eval` / `eval_in_frame` response without a second JSON parse when the
/// helper returns `"value"` directly, falling back to legacy `"value_json"` string parsing.
fn decode_webkit_eval_value(mut res: Value) -> Value {
    if let Some(val) = res.get_mut("value") {
        val.take()
    } else if let Some(raw_json) = res["value_json"].as_str() {
        serde_json::from_str(raw_json).unwrap_or(Value::Null)
    } else {
        Value::Null
    }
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

/// Standby prewarmed default-config WebKit context ready for instant claim.
struct PrewarmedWebKitSlot {
    context_id: String,
    page_id: String,
    viewport: ViewportConfig,
    events_tx: broadcast::Sender<EngineRawEvent>,
    route_sink: Arc<Mutex<PageRouteSink>>,
    proxy: Arc<ContextProxy>,
}

const WEBKIT_PREWARM_MAX_LIVE_CONTEXTS: usize = 2;

struct ReplenishResetGuard(Arc<AtomicBool>);
impl Drop for ReplenishResetGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub struct WebKitEngine {
    transport: Arc<WebKitTransport>,
    shm_reader: Arc<ShmRingReader>,
    baseline_xpc_pids: HashSet<u32>,
    prewarmed: Arc<Mutex<Option<PrewarmedWebKitSlot>>>,
    live_contexts: Arc<AtomicUsize>,
    replenishing: Arc<AtomicBool>,
    shutting_down: Arc<AtomicBool>,
}

impl WebKitEngine {
    pub fn helper_pid(&self) -> Option<u32> {
        self.transport.is_alive().then(|| self.transport.pid())
    }

    pub async fn launch(runtime_dir: &std::path::Path) -> Result<Arc<Self>, EngineError> {
        let binary = resolve_webkit_helper_binary()?;
        let baseline_xpc_pids = snapshot_webkit_xpc_pids();
        let transport = WebKitTransport::spawn(&binary, runtime_dir).await?;
        Ok(Arc::new(Self {
            transport,
            shm_reader: Arc::new(ShmRingReader::new()),
            baseline_xpc_pids,
            prewarmed: Arc::new(Mutex::new(None)),
            live_contexts: Arc::new(AtomicUsize::new(0)),
            replenishing: Arc::new(AtomicBool::new(false)),
            shutting_down: Arc::new(AtomicBool::new(false)),
        }))
    }

    fn can_use_prewarmed(opts: &ContextOptions) -> bool {
        opts.extra_headers.is_empty()
            && opts.http_credentials.is_none()
            && !opts.ignore_https_errors
            && opts.javascript_enabled
            && opts.accept_downloads
            && !opts.offline
            && opts.proxy.is_none()
            && opts.user_agent.is_none()
            && !opts.is_mobile
            && !opts.has_touch
            && !opts.bypass_csp
            && opts.service_workers != ServiceWorkersPolicy::Block
    }

    async fn create_prewarmed_slot(
        transport: &Arc<WebKitTransport>,
    ) -> Result<PrewarmedWebKitSlot, EngineError> {
        let viewport = ViewportConfig::default();
        let proxy = ContextProxy::start(BTreeMap::new(), None, None).await?;
        let res = match transport
            .call(
                "create_context",
                json!({
                    "width": viewport.width,
                    "height": viewport.height,
                    "device_scale_factor": viewport.device_scale_factor,
                    "extra_headers": {},
                    "ignore_https_errors": false,
                    "javascript_enabled": true,
                    "accept_downloads": true,
                    "proxy_port": proxy.port(),
                    "proxy_username": proxy.username(),
                    "proxy_password": proxy.password(),
                }),
            )
            .await
        {
            Ok(v) => v,
            Err(e) => {
                proxy.shutdown().await;
                return Err(e);
            }
        };

        let ctx_id = match res["context_id"].as_str() {
            Some(s) => s.to_string(),
            None => {
                proxy.shutdown().await;
                return Err(EngineError::Internal("missing WebKit context_id".into()));
            }
        };
        let page_id = match res["page_id"].as_str() {
            Some(s) => s.to_string(),
            None => {
                proxy.shutdown().await;
                return Err(EngineError::Internal("missing WebKit page_id".into()));
            }
        };
        let native_proxy_active = res["native_proxy_active"].as_bool().unwrap_or(false);
        if !native_proxy_active {
            proxy.shutdown().await;
        }

        let (events_tx, _) = broadcast::channel(256);
        let route_sink = Arc::new(Mutex::new(PageRouteSink::new()));
        if native_proxy_active {
            proxy.set_active(true);
            proxy
                .register_page(&page_id, events_tx.clone(), Arc::clone(&route_sink))
                .await;
        }
        transport
            .register_page(
                &page_id,
                PageEventDispatch {
                    events_tx: events_tx.clone(),
                    routes: Arc::clone(&route_sink),
                },
            )
            .await;

        Ok(PrewarmedWebKitSlot {
            context_id: ctx_id,
            page_id,
            viewport,
            events_tx,
            route_sink,
            proxy,
        })
    }

    async fn dispose_prewarmed_slot(transport: &WebKitTransport, slot: PrewarmedWebKitSlot) {
        slot.proxy.shutdown().await;
        transport.unregister_page(&slot.page_id).await;
        let _ = transport
            .call("dispose_context", json!({ "context_id": slot.context_id }))
            .await;
    }

    fn maybe_spawn_replenish(&self) {
        if self.shutting_down.load(Ordering::Acquire) || !self.transport.is_alive() {
            return;
        }
        if self.live_contexts.load(Ordering::Acquire) > WEBKIT_PREWARM_MAX_LIVE_CONTEXTS {
            return;
        }
        if self
            .replenishing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let transport = Arc::clone(&self.transport);
        let prewarmed = Arc::clone(&self.prewarmed);
        let live_contexts = Arc::clone(&self.live_contexts);
        let replenishing = Arc::clone(&self.replenishing);
        let shutting_down = Arc::clone(&self.shutting_down);
        tokio::spawn(async move {
            let _reset = ReplenishResetGuard(replenishing);
            if shutting_down.load(Ordering::Acquire)
                || !transport.is_alive()
                || live_contexts.load(Ordering::Acquire) > WEBKIT_PREWARM_MAX_LIVE_CONTEXTS
                || prewarmed.lock().await.is_some()
            {
                return;
            }
            if let Ok(slot) = Self::create_prewarmed_slot(&transport).await {
                if shutting_down.load(Ordering::Acquire)
                    || !transport.is_alive()
                    || live_contexts.load(Ordering::Acquire) > WEBKIT_PREWARM_MAX_LIVE_CONTEXTS
                {
                    Self::dispose_prewarmed_slot(&transport, slot).await;
                    return;
                }
                let mut guard = prewarmed.lock().await;
                if !shutting_down.load(Ordering::Acquire) && guard.is_none() {
                    *guard = Some(slot);
                } else {
                    drop(guard);
                    Self::dispose_prewarmed_slot(&transport, slot).await;
                }
            }
        });
    }
}

#[async_trait]
impl BrowserEngine for WebKitEngine {
    fn kind(&self) -> EngineKind {
        EngineKind::WebKit
    }

    fn capabilities(&self) -> EngineCapabilities {
        EngineCapabilities {
            supports_backend_node_id: false,
            supports_freeze_lifecycle: true,
            supports_network_body: true,
            supports_network_interception: true,
        }
    }

    fn browser_version(&self) -> Option<String> {
        static WK_VER: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let v = WK_VER.get_or_init(|| {
            if let Ok(raw) = std::fs::read_to_string(
                "/System/Library/Frameworks/WebKit.framework/Versions/A/Resources/version.plist",
            ) {
                if let Some(ver) = parse_webkit_version_plist(&raw) {
                    return ver;
                }
            }
            "18.0".to_string()
        });
        Some(v.clone())
    }

    async fn health_check(&self) -> Result<EngineHealth, EngineError> {
        let alive = self.transport.health_check();
        let pid = Some(self.transport.pid());
        let tree_rss_bytes = if alive {
            webkit_footprint_bytes_async(self.transport.pid(), self.baseline_xpc_pids.clone()).await
        } else {
            0
        };
        let prewarmed_count = usize::from(self.prewarmed.lock().await.is_some());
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
        if opts.proxy.is_some() {
            return Err(EngineError::coded(
                ErrorCode::UnsupportedByEngine,
                "use.{proxy} is not supported by the WebKit engine; run this test on Chromium"
                    .to_string(),
                false,
            ));
        }
        if opts.bypass_csp {
            return Err(EngineError::coded(
                ErrorCode::UnsupportedByEngine,
                "use.{bypassCSP} is not supported by the WebKit engine (WKWebView does not expose a CSP bypass API); run this test on Chromium"
                    .to_string(),
                false,
            ));
        }
        if let Some(ref ua) = opts.user_agent {
            validate_user_agent(ua)?;
        }

        // Fast-path: claim the 1-slot prewarmed standby context for default options.
        if !self.shutting_down.load(Ordering::Acquire)
            && Self::can_use_prewarmed(&opts)
            && self.transport.is_alive()
        {
            let standby = self.prewarmed.lock().await.take();
            if let Some(slot) = standby {
                if slot.viewport != opts.viewport {
                    if let Err(err) = self
                        .transport
                        .call(
                            "set_viewport",
                            json!({
                                "page_id": slot.page_id,
                                "width": opts.viewport.width,
                                "height": opts.viewport.height,
                                "device_scale_factor": opts.viewport.device_scale_factor,
                            }),
                        )
                        .await
                    {
                        Self::dispose_prewarmed_slot(&self.transport, slot).await;
                        return Err(err);
                    }
                }
                self.live_contexts.fetch_add(1, Ordering::AcqRel);
                self.maybe_spawn_replenish();
                return Ok(Box::new(WebKitContext {
                    context_id: slot.context_id,
                    page_id: slot.page_id,
                    viewport: Arc::new(Mutex::new(opts.viewport)),
                    media_emulation: Arc::new(Mutex::new(MediaEmulationState::default())),
                    transport: Arc::clone(&self.transport),
                    shm_reader: Arc::clone(&self.shm_reader),
                    events_tx: slot.events_tx,
                    route_sink: slot.route_sink,
                    javascript_enabled: true,
                    proxy: slot.proxy,
                    is_root: true,
                    live_contexts: Arc::clone(&self.live_contexts),
                    disposed: AtomicBool::new(false),
                }));
            }
        }

        let proxy = ContextProxy::start(
            opts.extra_headers.clone(),
            opts.http_credentials.clone(),
            opts.user_agent.clone(),
        )
        .await?;
        if opts.offline {
            proxy.set_offline(true).await;
        }

        let res = match self
            .transport
            .call(
                "create_context",
                json!({
                    "width": opts.viewport.width,
                    "height": opts.viewport.height,
                    "device_scale_factor": opts.viewport.device_scale_factor,
                    "extra_headers": opts.extra_headers,
                    "ignore_https_errors": opts.ignore_https_errors,
                    "javascript_enabled": opts.javascript_enabled,
                    "accept_downloads": opts.accept_downloads,
                    "user_agent": opts.user_agent,
                    "has_touch": opts.has_touch,
                    "is_mobile": opts.is_mobile,
                    "offline": opts.offline,
                    "proxy_port": proxy.port(),
                    "proxy_username": proxy.username(),
                    "proxy_password": proxy.password(),
                }),
            )
            .await
        {
            Ok(v) => v,
            Err(e) => {
                proxy.shutdown().await;
                return Err(e);
            }
        };

        let ctx_id = match res["context_id"].as_str() {
            Some(s) => s.to_string(),
            None => {
                proxy.shutdown().await;
                return Err(EngineError::Internal("missing WebKit context_id".into()));
            }
        };
        let page_id = match res["page_id"].as_str() {
            Some(s) => s.to_string(),
            None => {
                proxy.shutdown().await;
                return Err(EngineError::Internal("missing WebKit page_id".into()));
            }
        };
        let native_proxy_active = res["native_proxy_active"].as_bool().unwrap_or(false);

        if !native_proxy_active {
            proxy.shutdown().await;
            if opts.http_credentials.is_some() {
                let _ = self
                    .transport
                    .call("dispose_context", json!({ "context_id": ctx_id }))
                    .await;
                return Err(EngineError::coded(
                    ErrorCode::UnsupportedByEngine,
                    "use.{httpCredentials} requires macOS 14+ on the WebKit engine; run this test on Chromium"
                        .to_string(),
                    false,
                ));
            }
        }

        let (events_tx, _) = broadcast::channel(256);
        let route_sink = Arc::new(Mutex::new(PageRouteSink::new()));
        if native_proxy_active {
            proxy.set_active(true);
            proxy
                .register_page(&page_id, events_tx.clone(), Arc::clone(&route_sink))
                .await;
        }
        self.transport
            .register_page(
                &page_id,
                PageEventDispatch {
                    events_tx: events_tx.clone(),
                    routes: Arc::clone(&route_sink),
                },
            )
            .await;

        self.live_contexts.fetch_add(1, Ordering::AcqRel);
        if Self::can_use_prewarmed(&opts) {
            self.maybe_spawn_replenish();
        } else if self.live_contexts.load(Ordering::Acquire) > WEBKIT_PREWARM_MAX_LIVE_CONTEXTS {
            if let Some(slot) = self.prewarmed.lock().await.take() {
                Self::dispose_prewarmed_slot(&self.transport, slot).await;
            }
        }

        let ctx = WebKitContext {
            context_id: ctx_id,
            page_id,
            viewport: Arc::new(Mutex::new(opts.viewport)),
            media_emulation: Arc::new(Mutex::new(MediaEmulationState::default())),
            transport: Arc::clone(&self.transport),
            shm_reader: Arc::clone(&self.shm_reader),
            events_tx,
            route_sink,
            javascript_enabled: opts.javascript_enabled,
            proxy,
            is_root: true,
            live_contexts: Arc::clone(&self.live_contexts),
            disposed: AtomicBool::new(false),
        };
        if opts.service_workers == ServiceWorkersPolicy::Block {
            if let Err(err) = ctx.add_init_script(BLOCK_SERVICE_WORKERS_INIT_SCRIPT).await {
                let _ = ctx.dispose().await;
                return Err(err);
            }
        }
        Ok(Box::new(ctx))
    }

    async fn shutdown(&self) -> Result<(), EngineError> {
        self.shutting_down.store(true, Ordering::Release);
        if let Some(slot) = self.prewarmed.lock().await.take() {
            Self::dispose_prewarmed_slot(&self.transport, slot).await;
        }
        self.transport.shutdown().await;
        Ok(())
    }
}

pub struct WebKitContext {
    context_id: String,
    page_id: String,
    viewport: Arc<Mutex<ViewportConfig>>,
    media_emulation: Arc<Mutex<MediaEmulationState>>,
    transport: Arc<WebKitTransport>,
    shm_reader: Arc<ShmRingReader>,
    events_tx: broadcast::Sender<EngineRawEvent>,
    route_sink: Arc<Mutex<PageRouteSink>>,
    javascript_enabled: bool,
    proxy: Arc<ContextProxy>,
    is_root: bool,
    live_contexts: Arc<AtomicUsize>,
    disposed: AtomicBool,
}

fn saturating_dec(counter: &AtomicUsize) {
    let mut cur = counter.load(Ordering::Acquire);
    while cur > 0 {
        match counter.compare_exchange_weak(cur, cur - 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(next) => cur = next,
        }
    }
}

impl Drop for WebKitContext {
    fn drop(&mut self) {
        if self.is_root && !self.disposed.swap(true, Ordering::AcqRel) {
            saturating_dec(&self.live_contexts);
        }
    }
}

#[async_trait]
impl EngineContext for WebKitContext {
    fn context_id(&self) -> &str {
        &self.context_id
    }

    async fn primary_page(&self) -> Result<Box<dyn EnginePage>, EngineError> {
        Ok(Box::new(WebKitPage {
            page_id: self.page_id.clone(),
            viewport: Arc::clone(&self.viewport),
            media_emulation: Arc::clone(&self.media_emulation),
            transport: Arc::clone(&self.transport),
            shm_reader: Arc::clone(&self.shm_reader),
            events_tx: self.events_tx.clone(),
            route_sink: Arc::clone(&self.route_sink),
            javascript_enabled: self.javascript_enabled,
            proxy: Arc::clone(&self.proxy),
            handles: Mutex::new(WebKitHandleRegistry::default()),
            handle_registry_key: next_wk_handle_registry_key(&self.page_id),
        }))
    }

    async fn set_cookies(&self, cookies: Vec<CookieRecord>) -> Result<(), EngineError> {
        if cookies.is_empty() {
            return Ok(());
        }
        self.transport
            .call(
                "set_cookies",
                json!({
                    "context_id": self.context_id,
                    "cookies": cookies,
                }),
            )
            .await?;
        Ok(())
    }

    async fn get_cookies(&self) -> Result<Vec<CookieRecord>, EngineError> {
        let res = self
            .transport
            .call(
                "get_cookies",
                json!({
                    "context_id": self.context_id,
                }),
            )
            .await?;
        let cookies = serde_json::from_value(res["cookies"].clone()).unwrap_or_default();
        Ok(cookies)
    }

    async fn add_init_script(&self, script: &str) -> Result<(), EngineError> {
        self.transport
            .call(
                "add_init_script",
                json!({
                    "context_id": self.context_id,
                    "script": script,
                }),
            )
            .await?;
        Ok(())
    }

    async fn seed_storage_origins(
        &self,
        origins: Vec<(String, Vec<(String, String)>)>,
    ) -> Result<(), EngineError> {
        if origins.is_empty() {
            return Ok(());
        }
        let payload: Vec<Value> = origins
            .into_iter()
            .map(|(origin, entries)| {
                let ls: Vec<Value> = entries
                    .into_iter()
                    .map(|(name, value)| json!({ "name": name, "value": value }))
                    .collect();
                json!({ "origin": origin, "localStorage": ls })
            })
            .collect();
        self.transport
            .call(
                "seed_storage_origins",
                json!({
                    "context_id": self.context_id,
                    "origins": payload,
                }),
            )
            .await?;
        Ok(())
    }

    async fn set_extra_headers(&self, headers: BTreeMap<String, String>) -> Result<(), EngineError> {
        playright_protocol::validate_extra_headers(&headers)
            .map_err(|msg| EngineError::coded(ErrorCode::InvalidRequest, msg, false))?;
        if self.proxy.is_active() {
            self.proxy.set_extra_headers(headers.clone()).await;
        }
        self.transport
            .call(
                "set_extra_headers",
                json!({
                    "context_id": self.context_id,
                    "headers": headers,
                }),
            )
            .await?;
        Ok(())
    }

    async fn grant_permissions(
        &self,
        permissions: &[String],
        origin: Option<&str>,
    ) -> Result<(), EngineError> {
        if permissions.is_empty() {
            return Ok(());
        }
        self.transport
            .call(
                "grant_permissions",
                json!({
                    "context_id": self.context_id,
                    "permissions": permissions,
                    "origin": origin,
                }),
            )
            .await?;
        Ok(())
    }

    async fn clear_permissions(&self) -> Result<(), EngineError> {
        self.transport
            .call(
                "clear_permissions",
                json!({
                    "context_id": self.context_id,
                }),
            )
            .await?;
        Ok(())
    }

    async fn set_offline(&self, offline: bool) -> Result<(), EngineError> {
        if self.proxy.is_active() {
            self.proxy.set_offline(offline).await;
            self.transport
                .call(
                    "set_offline",
                    json!({
                        "context_id": self.context_id,
                        "offline": offline,
                    }),
                )
                .await?;
            return Ok(());
        }
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "context.setOffline() requires macOS 14+ on the WebKit engine; run this test on Chromium"
                .to_string(),
            false,
        ))
    }

    async fn set_geolocation(
        &self,
        _geolocation: Option<playright_protocol::GeolocationSpec>,
    ) -> Result<(), EngineError> {
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "context.setGeolocation() is not supported by the WebKit engine; run this test on Chromium"
                .to_string(),
            false,
        ))
    }

    async fn set_http_credentials(
        &self,
        http_credentials: Option<playright_protocol::HttpCredentialsSpec>,
    ) -> Result<(), EngineError> {
        if self.proxy.is_active() {
            self.proxy.set_http_credentials(http_credentials).await;
            return Ok(());
        }
        if http_credentials.is_none() {
            return Ok(());
        }
        Err(EngineError::coded(
            ErrorCode::UnsupportedByEngine,
            "context.setHTTPCredentials() requires macOS 14+ on the WebKit engine; run this test on Chromium"
                .to_string(),
            false,
        ))
    }

    async fn clear_cookies(&self) -> Result<(), EngineError> {
        self.transport
            .call(
                "clear_cookies",
                json!({
                    "context_id": self.context_id,
                }),
            )
            .await?;
        Ok(())
    }

    async fn delete_cookies(
        &self,
        cookies: Vec<playright_protocol::CookieDeleteSpec>,
    ) -> Result<(), EngineError> {
        if cookies.is_empty() {
            return Ok(());
        }
        let specs: Vec<Value> = cookies
            .into_iter()
            .map(|c| {
                json!({
                    "name": c.name,
                    "domain": c.domain,
                    "path": c.path,
                })
            })
            .collect();
        self.transport
            .call(
                "clear_cookies",
                json!({
                    "context_id": self.context_id,
                    "cookies": specs,
                }),
            )
            .await?;
        Ok(())
    }

    async fn new_page_context(&self) -> Result<Box<dyn EngineContext>, EngineError> {
        let res = self
            .transport
            .call(
                "create_child_page",
                json!({
                    "context_id": self.context_id,
                }),
            )
            .await?;
        let ctx_id = res["context_id"]
            .as_str()
            .ok_or_else(|| EngineError::Internal("missing WebKit child context_id".into()))?
            .to_string();
        let page_id = res["page_id"]
            .as_str()
            .ok_or_else(|| EngineError::Internal("missing WebKit child page_id".into()))?
            .to_string();

        let (events_tx, _) = broadcast::channel(256);
        let route_sink = Arc::new(Mutex::new(PageRouteSink::new()));
        if self.proxy.is_active() {
            self.proxy
                .register_page(&page_id, events_tx.clone(), Arc::clone(&route_sink))
                .await;
        }
        self.transport
            .register_page(
                &page_id,
                PageEventDispatch {
                    events_tx: events_tx.clone(),
                    routes: Arc::clone(&route_sink),
                },
            )
            .await;

        let vp = self.viewport.lock().await.clone();
        Ok(Box::new(WebKitContext {
            context_id: ctx_id,
            page_id,
            viewport: Arc::new(Mutex::new(vp)),
            media_emulation: Arc::new(Mutex::new(MediaEmulationState::default())),
            transport: Arc::clone(&self.transport),
            shm_reader: Arc::clone(&self.shm_reader),
            events_tx,
            route_sink,
            javascript_enabled: self.javascript_enabled,
            proxy: Arc::clone(&self.proxy),
            is_root: false,
            live_contexts: Arc::clone(&self.live_contexts),
            disposed: AtomicBool::new(false),
        }))
    }

    async fn claim_popup_context(
        &self,
        timeout_ms: u64,
    ) -> Result<Option<Box<dyn EngineContext>>, EngineError> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let res = self
                .transport
                .call(
                    "claim_popup",
                    json!({ "page_id": self.page_id }),
                )
                .await?;
            if res["found"].as_bool().unwrap_or(false) {
                let ctx_id = res["context_id"]
                    .as_str()
                    .ok_or_else(|| EngineError::Internal("missing popup context_id".into()))?
                    .to_string();
                let page_id = res["page_id"]
                    .as_str()
                    .ok_or_else(|| EngineError::Internal("missing popup page_id".into()))?
                    .to_string();

                let (events_tx, _) = broadcast::channel(256);
                let route_sink = Arc::new(Mutex::new(PageRouteSink::new()));
                if self.proxy.is_active() {
                    self.proxy
                        .register_page(&page_id, events_tx.clone(), Arc::clone(&route_sink))
                        .await;
                }
                self.transport
                    .register_page(
                        &page_id,
                        PageEventDispatch {
                            events_tx: events_tx.clone(),
                            routes: Arc::clone(&route_sink),
                        },
                    )
                    .await;

                let vp = self.viewport.lock().await.clone();
                let child = WebKitContext {
                    context_id: ctx_id,
                    page_id,
                    viewport: Arc::new(Mutex::new(vp)),
                    media_emulation: Arc::new(Mutex::new(MediaEmulationState::default())),
                    transport: Arc::clone(&self.transport),
                    shm_reader: Arc::clone(&self.shm_reader),
                    events_tx,
                    route_sink,
                    javascript_enabled: self.javascript_enabled,
                    proxy: Arc::clone(&self.proxy),
                    is_root: false,
                    live_contexts: Arc::clone(&self.live_contexts),
                    disposed: AtomicBool::new(false),
                };
                let nav_deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
                loop {
                    if let Ok(val) = self
                        .transport
                        .call("current_url_title", json!({ "page_id": &child.page_id }))
                        .await
                    {
                        let u = val["url"].as_str().unwrap_or_default();
                        let loading = val["is_loading"].as_bool().unwrap_or(false);
                        if !u.is_empty() && u != "about:blank" && !loading {
                            break;
                        }
                    }
                    if tokio::time::Instant::now() >= nav_deadline {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                return Ok(Some(Box::new(child)));
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn dispose(&self) -> Result<(), EngineError> {
        if self.disposed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        if self.is_root {
            saturating_dec(&self.live_contexts);
            self.proxy.shutdown().await;
        } else {
            self.proxy.unregister_page(&self.page_id).await;
        }
        self.transport.unregister_page(&self.page_id).await;
        let _ = self
            .transport
            .call(
                "dispose_context",
                json!({ "context_id": self.context_id }),
            )
            .await;
        Ok(())
    }
}

/// The helper writes its events and replies on one ordered stream, and the transport dispatches
/// events inline: after the epilogue's reply, every signal the action caused is in `rx`.
struct WebKitNavigationSignals<'a> {
    page: &'a WebKitPage,
    rx: broadcast::Receiver<EngineRawEvent>,
    /// The same events, read while the epilogue runs: a dialog ends that wait.
    dialogs: broadcast::Receiver<EngineRawEvent>,
}

struct WebKitHitGuard<'a> {
    page: &'a WebKitPage,
    /// The page's events since the guard was armed: a dialog the click opened.
    dialogs: broadcast::Receiver<EngineRawEvent>,
}

#[async_trait]
impl HitGuard for WebKitHitGuard<'_> {
    async fn finish(mut self: Box<Self>) -> HitTarget {
        // WebKit delivers a click's events one at a time, and the click's reply can come before
        // the last ones: the guard is read only after all of them (`after_input`), or its
        // removal would let the `mouseup` and `click` of a missed click through.
        let stop = self.page.transport.call_with_timeout(
            "eval",
            json!({
                "page_id": self.page.page_id,
                "script": playright_engine::HIT_GUARD_STOP_JS,
                "await_promise": false,
                "world": "playright",
                "timeout_ms": playright_engine::HIT_GUARD_STOP_BUDGET.as_millis() as u64,
                "after_input": true,
            }),
            playright_engine::HIT_GUARD_STOP_BUDGET,
        );
        // A dialog the click opened holds the page's scripts: the click reached the page.
        let dialogs = &mut self.dialogs;
        let dialog_opened = async move {
            loop {
                match dialogs.recv().await {
                    Ok(EngineRawEvent::Telemetry(playright_protocol::TelemetryEventKind::Dialog { .. })) => return,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => std::future::pending::<()>().await,
                }
            }
        };
        tokio::select! {
            biased;
            answer = stop => HitTarget::from_stop(answer.map(decode_webkit_eval_value)),
            _ = dialog_opened => HitTarget::Reached,
        }
    }
}

#[async_trait]
impl NavigationSignals for WebKitNavigationSignals<'_> {
    async fn wait(mut self: Box<Self>, deadline: tokio::time::Instant) -> Result<Option<String>, EngineError> {
        // The epilogue answers once the page ran what the action triggered, however long that
        // takes; but a dialog the action opened blocks the page's scripts: then the action
        // returns at once, and the test can answer the dialog.
        let budget = deadline.saturating_duration_since(tokio::time::Instant::now());
        let epilogue = self
            .page
            .transport
            .call_with_timeout("input_epilogue", json!({ "page_id": self.page.page_id }), budget);
        let dialogs = &mut self.dialogs;
        let dialog_opened = async move {
            loop {
                match dialogs.recv().await {
                    Ok(EngineRawEvent::Telemetry(playright_protocol::TelemetryEventKind::Dialog { .. })) => return,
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
            EngineRawEvent::MainFrameNavigationCommitted { url } => Some(NavigationSignal::Committed(url.clone())),
            EngineRawEvent::MainFrameNavigationEnded | EngineRawEvent::TargetCrashed { .. } => {
                Some(NavigationSignal::Ended)
            }
            _ => None,
        })
        .await
    }
}

pub struct WebKitPage {
    page_id: String,
    viewport: Arc<Mutex<ViewportConfig>>,
    media_emulation: Arc<Mutex<MediaEmulationState>>,
    transport: Arc<WebKitTransport>,
    shm_reader: Arc<ShmRingReader>,
    events_tx: broadcast::Sender<EngineRawEvent>,
    route_sink: Arc<Mutex<PageRouteSink>>,
    javascript_enabled: bool,
    proxy: Arc<ContextProxy>,
    /// Bounded tracking map of live remote handles (`handle_id` -> `frame_id`), cap 2048.
    handles: Mutex<WebKitHandleRegistry>,
    /// Per-page unguessable symbol key for the in-page handle registry (`configurable: false, writable: false`).
    handle_registry_key: String,
}

static WK_HANDLE_KEY_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_wk_handle_registry_key(page_id: &str) -> String {
    let seq = WK_HANDLE_KEY_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("__pr_hreg_{}_{}_{}_{}", std::process::id(), page_id, seq, nanos)
}

const WK_MAX_TRACKED_HANDLES: usize = 2048;

#[derive(Default)]
struct WebKitHandleRegistry {
    handles: HashMap<String, Option<String>>,
    order: VecDeque<String>,
}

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

/// Fills `__PR_REDUCED_MOTION__` / `__PR_FORCED_COLORS__` / `__PR_CONTRAST__` in one pass.
fn fill_media_emulation_shim(
    template: &str,
    reduced_motion: Option<&str>,
    forced_colors: Option<&str>,
    contrast: Option<&str>,
) -> String {
    let js = |v: Option<&str>| serde_json::to_string(&v).unwrap_or_else(|_| "null".into());
    let (rm, fc, ct) = (js(reduced_motion), js(forced_colors), js(contrast));
    let mut out = String::with_capacity(template.len() + rm.len() + fc.len() + ct.len());
    let mut rest = template;
    while let Some(i) = rest.find("__PR_") {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        if let Some(t) = tail.strip_prefix("__PR_REDUCED_MOTION__") {
            out.push_str(&rm);
            rest = t;
        } else if let Some(t) = tail.strip_prefix("__PR_FORCED_COLORS__") {
            out.push_str(&fc);
            rest = t;
        } else if let Some(t) = tail.strip_prefix("__PR_CONTRAST__") {
            out.push_str(&ct);
            rest = t;
        } else {
            out.push_str("__PR_");
            rest = &tail["__PR_".len()..];
        }
    }
    out.push_str(rest);
    out
}

/// Locale and timezone emulation page script; `__PR_LOCALE__` / `__PR_TZ__` are filled in.
const EMULATION_SHIM_JS: &str = include_str!("emulation_shim.js");

/// Media feature emulation page script (`prefers-reduced-motion`, `forced-colors`, `prefers-contrast`).
const MEDIA_EMULATION_SHIM_JS: &str = include_str!("media_emulation_shim.js");

/// `page.mouse.wheel()` as a page script: the wheel event at the pointer, then the scroll.
const WHEEL_SHIM_JS: &str = include_str!("wheel_shim.js");

/// JS snippet resolving `(window.__pr_loc_target, css)` across light DOM, open shadow roots,
/// and same-origin iframes in WebKit's `"playright"` isolated world.
const WEBKIT_RESOLVE_TARGET_EL_JS: &str = r#"const splitCommaCss = (sel) => {
    if (!sel || !sel.trim()) return [];
    const parts = [];
    let br = 0, pr = 0, q = '', start = 0;
    for (let i = 0; i < sel.length; i++) {
      const c = sel[i];
      if (q) { if (c === '\\') i++; else if (c === q) q = ''; continue; }
      if (c === '"' || c === "'") { q = c; continue; }
      if (c === '[') { br++; continue; }
      if (c === ']') { if (br > 0) br--; continue; }
      if (c === '(') { pr++; continue; }
      if (c === ')') { if (pr > 0) pr--; continue; }
      if (br === 0 && pr === 0 && c === ',') {
        const p = sel.slice(start, i).trim();
        if (!p) return [];
        parts.push(p);
        start = i + 1;
      }
    }
    const tail = sel.slice(start).trim();
    if (!tail) return [];
    parts.push(tail);
    return parts;
  };
  const splitDescendantCss = (sel) => {
    const splits = [];
    let br = 0, pr = 0, q = '';
    for (let i = 0; i < sel.length; i++) {
      const c = sel[i];
      if (q) { if (c === '\\') i++; else if (c === q) q = ''; continue; }
      if (c === '"' || c === "'") { q = c; continue; }
      if (c === '[') { br++; continue; }
      if (c === ']') { if (br > 0) br--; continue; }
      if (c === '(') { pr++; continue; }
      if (c === ')') { if (pr > 0) pr--; continue; }
      if (br === 0 && pr === 0 && /\s/.test(c)) {
        let j = i;
        while (j < sel.length && /\s/.test(sel[j])) j++;
        const prev = sel.slice(0, i).trimEnd();
        const next = sel.slice(j).trimStart();
        const prevLast = prev[prev.length - 1];
        const nextFirst = next[0];
        if (prev && next
            && prevLast !== '>' && prevLast !== '+' && prevLast !== '~' && prevLast !== ','
            && nextFirst !== '>' && nextFirst !== '+' && nextFirst !== '~' && nextFirst !== ',') {
          splits.push([prev, next]);
        }
        i = j - 1;
      }
    }
    return splits;
  };
  const deepMemo = new WeakMap();
  const deepAllMemo = new WeakMap();
  const treeMeta = new WeakMap();
  const getTreeMeta = (base) => {
    let m = treeMeta.get(base);
    if (!m) {
      const shadows = [];
      const frames = [];
      if (base.querySelectorAll) {
        for (const n of base.querySelectorAll('*')) {
          if (n.shadowRoot) shadows.push(n.shadowRoot);
          if (n.tagName === 'IFRAME' || n.tagName === 'FRAME') frames.push(n);
        }
      }
      m = { shadows, frames };
      treeMeta.set(base, m);
    }
    return m;
  };
  const deepQueryAllBranch = (branchSel, root) => {
    let byRoot = deepAllMemo.get(root);
    if (!byRoot) { byRoot = new Map(); deepAllMemo.set(root, byRoot); }
    if (byRoot.has(branchSel)) return byRoot.get(branchSel);
    const out = [];
    const seen = new Set();
    const push = (el) => { if (el && !seen.has(el)) { seen.add(el); out.push(el); } };
    byRoot.set(branchSel, out);
    try {
      const direct = root.querySelectorAll(branchSel);
      for (let i = 0; i < direct.length; i++) push(direct[i]);
    } catch (_) {}
    const base = root === document ? document.documentElement : root;
    if (!base) return out;
    const meta = getTreeMeta(base);
    if (meta.shadows.length > 0) {
      for (const [hostPart, innerPart] of splitDescendantCss(branchSel)) {
        for (const hostHit of deepQueryAllBranch(hostPart, root)) {
          if (hostHit && hostHit.shadowRoot) {
            for (const innerHit of deepQueryAllBranch(innerPart, hostHit.shadowRoot)) {
              push(innerHit);
            }
          }
        }
      }
      for (const sr of meta.shadows) {
        for (const found of deepQueryAllBranch(branchSel, sr)) push(found);
      }
    }
    for (const fr of meta.frames) {
      try {
        if (fr.contentDocument) {
          for (const found of deepQueryAllBranch(branchSel, fr.contentDocument)) push(found);
        }
      } catch (_) {}
    }
    return out;
  };
  const deepQueryBranch = (branchSel, root) => {
    let byRoot = deepMemo.get(root);
    if (!byRoot) { byRoot = new Map(); deepMemo.set(root, byRoot); }
    if (byRoot.has(branchSel)) return byRoot.get(branchSel);
    byRoot.set(branchSel, null);
    try {
      const direct = root.querySelector(branchSel);
      if (direct) { byRoot.set(branchSel, direct); return direct; }
    } catch (_) {}
    const base = root === document ? document.documentElement : root;
    if (!base) return null;
    const meta = getTreeMeta(base);
    if (meta.shadows.length > 0) {
      for (const [hostPart, innerPart] of splitDescendantCss(branchSel)) {
        for (const hostHit of deepQueryAllBranch(hostPart, root)) {
          if (hostHit && hostHit.shadowRoot) {
            const innerHit = deepQueryBranch(innerPart, hostHit.shadowRoot);
            if (innerHit) { byRoot.set(branchSel, innerHit); return innerHit; }
          }
        }
      }
      for (const sr of meta.shadows) {
        const hit = deepQueryBranch(branchSel, sr);
        if (hit) { byRoot.set(branchSel, hit); return hit; }
      }
    }
    for (const fr of meta.frames) {
      try {
        if (fr.contentDocument) {
          const hit = deepQueryBranch(branchSel, fr.contentDocument);
          if (hit) { byRoot.set(branchSel, hit); return hit; }
        }
      } catch (_) {}
    }
    return null;
  };
  const deepQuery = (sel, root = document) => {
    if (!sel) return null;
    try {
      const direct = root.querySelector(sel);
      if (direct) return direct;
    } catch (_) {
      return null;
    }
    for (const branch of splitCommaCss(sel)) {
      const hit = deepQueryBranch(branch, root);
      if (hit) return hit;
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

impl WebKitPage {
    async fn mouse_button_op(
        &self,
        op: &str,
        button: MouseButton,
        click_count: u8,
    ) -> Result<(), EngineError> {
        let btn = match button {
            MouseButton::Left => "left",
            MouseButton::Right => "right",
            MouseButton::Middle => "middle",
        };
        self.transport
            .call(
                op,
                json!({ "page_id": self.page_id, "button": btn, "click_count": click_count }),
            )
            .await?;
        Ok(())
    }

    async fn eval_in_world_raw(
        &self,
        world: &str,
        script: &str,
        await_promise: bool,
        timeout_ms: u64,
    ) -> Result<Value, EngineError> {
        let rpc_timeout = Duration::from_millis(timeout_ms)
            .saturating_add(Duration::from_secs(5))
            .max(Duration::from_secs(30));
        let res = self
            .transport
            .call_with_timeout(
                "eval",
                json!({
                    "page_id": self.page_id,
                    "script": script,
                    "await_promise": await_promise,
                    "world": world,
                    "timeout_ms": timeout_ms,
                }),
                rpc_timeout,
            )
            .await?;
        Ok(decode_webkit_eval_value(res))
    }

    async fn eval_in_world_with_timeout(
        &self,
        world: &str,
        script: &str,
        await_promise: bool,
        timeout_ms: u64,
    ) -> Result<Value, EngineError> {
        let parsed = self
            .eval_in_world_raw(world, script, await_promise, timeout_ms)
            .await?;
        if world == "playright" && parsed.as_str() == Some(LOCATOR_RUNTIME_SENTINEL) {
            self.eval_in_world_raw("playright", playright_world_self_heal_js(), false, 5_000)
                .await?;
            return self
                .eval_in_world_raw(world, script, await_promise, timeout_ms)
                .await;
        }
        Ok(parsed)
    }

    async fn eval_in_world(
        &self,
        world: &str,
        script: &str,
        await_promise: bool,
    ) -> Result<Value, EngineError> {
        let timeout_ms = if await_promise { 20_000 } else { 2_500 };
        self.eval_in_world_with_timeout(world, script, await_promise, timeout_ms)
            .await
    }

    async fn current_url_title_loading(&self) -> Result<(String, String, bool), EngineError> {
        let res = self
            .transport
            .call("current_url_title", json!({ "page_id": self.page_id }))
            .await?;
        let url = res["url"].as_str().unwrap_or("about:blank").to_string();
        let title = res["title"].as_str().unwrap_or("").to_string();
        let loading = res["is_loading"].as_bool().unwrap_or(false);
        Ok((url, title, loading))
    }

    fn is_eval_interrupted_by_nav(err: &EngineError) -> bool {
        let msg = err.to_string();
        msg.contains("navigation committed during JS evaluation")
            || msg.contains("WebContent process terminated")
            || msg.contains("JavaScript evaluation timed out")
    }

    async fn eval_with_nav_retry(
        &self,
        world: &str,
        timeout_ms: u64,
        await_promise: bool,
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
            let rpc_timeout = if await_promise {
                script_budget.saturating_add(5_000).max(5_000)
            } else {
                5_000
            };
            let script = build_js(script_budget);
            match self
                .eval_in_world_with_timeout(world, &script, await_promise, rpc_timeout)
                .await
            {
                Ok(v) => return Ok(v),
                Err(err) if Self::is_eval_interrupted_by_nav(&err) => {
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
}

struct CapturedShmSlot {
    slot_guard: tokio::sync::OwnedMutexGuard<Option<crate::shm::MappedSlot>>,
    shm_name: String,
    width: u32,
    height: u32,
    css_width: u32,
    css_height: u32,
    byte_len: usize,
}

impl WebKitPage {
    /// Captures an RGBA8 snapshot into an exclusively locked, unretired SHM ring slot.
    /// Returns `Ok(None)` if all ring slots were previously retired due to timed-out/cancelled
    /// snapshot requests.
    async fn capture_rgba_into_locked_slot(
        &self,
        opts: CaptureOptions,
    ) -> Result<Option<CapturedShmSlot>, EngineError> {
        let Some((slot_idx, slot_guard)) = self.shm_reader.lock_unretired_slot_owned().await
        else {
            return Ok(None);
        };

        // Fence slot reuse against async cancellation/timeout: if this future is dropped or
        // errors before the Swift helper replies `Ok`, permanently retire `slot_idx` so a late
        // `takeSnapshot` callback can never mutate memory behind an active `&[u8]` borrow.
        struct SlotRetireGuard<'a> {
            reader: &'a ShmRingReader,
            slot_idx: usize,
            armed: bool,
        }
        impl Drop for SlotRetireGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.reader.retire_slot(self.slot_idx);
                }
            }
        }

        let mut retire_guard = SlotRetireGuard {
            reader: &self.shm_reader,
            slot_idx,
            armed: true,
        };
        let info = self
            .transport
            .call(
                "capture_rgba",
                json!({
                    "page_id": self.page_id,
                    "full_page": opts.full_page,
                    "omit_background": opts.omit_background,
                    "slot": slot_idx,
                }),
            )
            .await?;
        retire_guard.armed = false;
        drop(retire_guard);

        let shm_name = info["shm_name"]
            .as_str()
            .ok_or_else(|| EngineError::Internal("missing shm_name from webkit helper".into()))?
            .to_string();
        let width = info["width"]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| v > 0)
            .ok_or_else(|| EngineError::Internal("invalid webkit snapshot width".into()))?;
        let height = info["height"]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| v > 0)
            .ok_or_else(|| EngineError::Internal("invalid webkit snapshot height".into()))?;
        let default_stride = u64::from(width)
            .checked_mul(4)
            .ok_or_else(|| EngineError::Internal("webkit snapshot stride overflow".into()))?;
        let stride = usize::try_from(info["stride"].as_u64().unwrap_or(default_stride))
            .map_err(|_| EngineError::Internal("webkit snapshot stride overflow".into()))?;
        let css_width = info["css_width"]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| v > 0)
            .unwrap_or(width);
        let css_height = info["css_height"]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| v > 0)
            .unwrap_or(height);
        let byte_len = (height as usize)
            .checked_mul(stride)
            .ok_or_else(|| EngineError::Internal("webkit snapshot size overflow".into()))?;
        let expected_packed = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4));
        if expected_packed != Some(byte_len) {
            return Err(EngineError::Internal(format!(
                "webkit snapshot stride mismatch: {width}x{height} stride={stride} byte_len={byte_len}"
            )));
        }

        Ok(Some(CapturedShmSlot {
            slot_guard,
            shm_name,
            width,
            height,
            css_width,
            css_height,
            byte_len,
        }))
    }
}

#[async_trait]
impl EnginePage for WebKitPage {
    fn page_id(&self) -> &str {
        &self.page_id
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
            playright_protocol::validate_referer_header(r)
                .map_err(|msg| EngineError::coded(ErrorCode::InvalidRequest, msg, false))?;
        }
        self.clear_tracked_handles().await;
        let nav_ref_id = if self.proxy.is_active() {
            if let Some(r) = referer.filter(|s| !s.is_empty()) {
                Some(
                    self.proxy
                        .register_nav_referer(Some(&self.page_id), url, r)
                        .await,
                )
            } else {
                None
            }
        } else {
            None
        };
        let nav_page_id = if self.proxy.is_active() {
            Some(self.proxy.register_pending_nav_page(&self.page_id, url).await)
        } else {
            None
        };
        let rpc_timeout = Duration::from_millis(timeout_ms)
            .saturating_add(Duration::from_secs(5))
            .max(Duration::from_secs(30));
        let mut params = json!({
            "page_id": self.page_id,
            "url": url,
            "timeout_ms": timeout_ms,
        });
        if let Some(r) = referer.filter(|s| !s.is_empty()) {
            params["referer"] = json!(r);
        }
        let call_res = self
            .transport
            .call_with_timeout("navigate", params, rpc_timeout)
            .await;
        if let Some(id) = nav_ref_id {
            self.proxy.clear_nav_referer(id).await;
        }
        if let Some(id) = nav_page_id {
            self.proxy.clear_pending_nav_page(id).await;
        }
        let res = call_res.map_err(|e| {
            if e.code() == ErrorCode::NavigationTimeout {
                e
            } else {
                EngineError::coded(ErrorCode::NavigationFailed, e.to_string(), false)
            }
        })?;
        Ok(NavigationOutcome {
            final_url: res["final_url"].as_str().unwrap_or(url).to_string(),
            title: res["title"].as_str().unwrap_or("").to_string(),
        })
    }

    async fn set_content(
        &self,
        html: &str,
        wait_until: &str,
        timeout_ms: u64,
    ) -> Result<(), EngineError> {
        engine_shared::set_content_via_eval(
            self.javascript_enabled,
            html,
            wait_until,
            timeout_ms,
            |script, limit_ms| async move {
                self.eval_in_world_with_timeout("page", &script, true, limit_ms)
                    .await
            },
            || async {
                self.eval_in_world("playright", "document.readyState", false)
                    .await
            },
        )
        .await
    }

    async fn document_http_status(&self) -> Option<u16> {
        let res = self
            .transport
            .call_with_timeout(
                "document_status",
                json!({ "page_id": self.page_id }),
                Duration::from_secs(2),
            )
            .await
            .ok()?;
        res["status"]
            .as_u64()
            .filter(|s| *s > 0)
            .and_then(|s| u16::try_from(s).ok())
    }

    async fn go_back(&self, timeout_ms: u64) -> Result<bool, EngineError> {
        self.clear_tracked_handles().await;
        let rpc_timeout = Duration::from_millis(timeout_ms)
            .saturating_add(Duration::from_secs(5))
            .max(Duration::from_secs(30));
        let res = self
            .transport
            .call_with_timeout(
                "go_back",
                json!({ "page_id": self.page_id, "timeout_ms": timeout_ms }),
                rpc_timeout,
            )
            .await?;
        Ok(res["navigated"].as_bool().unwrap_or(false))
    }

    async fn go_forward(&self, timeout_ms: u64) -> Result<bool, EngineError> {
        self.clear_tracked_handles().await;
        let rpc_timeout = Duration::from_millis(timeout_ms)
            .saturating_add(Duration::from_secs(5))
            .max(Duration::from_secs(30));
        let res = self
            .transport
            .call_with_timeout(
                "go_forward",
                json!({ "page_id": self.page_id, "timeout_ms": timeout_ms }),
                rpc_timeout,
            )
            .await?;
        Ok(res["navigated"].as_bool().unwrap_or(false))
    }

    async fn reload(&self, timeout_ms: u64) -> Result<(), EngineError> {
        self.clear_tracked_handles().await;
        let nav_page_id = if self.proxy.is_active() {
            if let Some((cur_url, _)) = self.committed_url().await {
                Some(
                    self.proxy
                        .register_pending_nav_page(&self.page_id, &cur_url)
                        .await,
                )
            } else {
                None
            }
        } else {
            None
        };
        let rpc_timeout = Duration::from_millis(timeout_ms)
            .saturating_add(Duration::from_secs(5))
            .max(Duration::from_secs(30));
        let res = self
            .transport
            .call_with_timeout(
                "reload",
                json!({ "page_id": self.page_id, "timeout_ms": timeout_ms }),
                rpc_timeout,
            )
            .await;
        if let Some(id) = nav_page_id {
            self.proxy.clear_pending_nav_page(id).await;
        }
        res?;
        Ok(())
    }

    async fn add_page_init_script(&self, script: &str) -> Result<(), EngineError> {
        self.transport
            .call(
                "add_page_init_script",
                json!({
                    "page_id": self.page_id,
                    "script": script,
                }),
            )
            .await?;
        Ok(())
    }

    async fn set_viewport(&self, viewport: ViewportConfig) -> Result<(), EngineError> {
        *self.viewport.lock().await = viewport.clone();
        self.transport
            .call(
                "set_viewport",
                json!({
                    "page_id": self.page_id,
                    "width": viewport.width,
                    "height": viewport.height,
                    "device_scale_factor": viewport.device_scale_factor,
                }),
            )
            .await?;
        Ok(())
    }

    async fn set_lifecycle_state(&self, state: LifecycleState) -> Result<(), EngineError> {
        let state_str = match state {
            LifecycleState::Active => "active",
            LifecycleState::Frozen => "frozen",
        };
        let _ = self
            .transport
            .call(
                "set_lifecycle_state",
                json!({ "page_id": self.page_id, "state": state_str }),
            )
            .await;
        Ok(())
    }

    async fn current_url(&self) -> Result<String, EngineError> {
        let res = self
            .transport
            .call("current_url_title", json!({ "page_id": self.page_id }))
            .await?;
        Ok(res["url"].as_str().unwrap_or("about:blank").to_string())
    }

    async fn current_title(&self) -> Result<String, EngineError> {
        let res = self
            .transport
            .call("current_url_title", json!({ "page_id": self.page_id }))
            .await?;
        Ok(res["title"].as_str().unwrap_or("").to_string())
    }

    async fn response_body(&self, request_id: &str) -> Result<(String, bool), EngineError> {
        if self.proxy.is_active() {
            if let Some(res) = self.proxy.get_response_body(request_id).await {
                return res;
            }
        }
        // Fallback: bodies kept by the page bridge (macOS < 14 or HTTPS fetch/XHR).
        let res = self
            .transport
            .call(
                "response_body",
                json!({ "page_id": self.page_id, "request_id": request_id }),
            )
            .await?;
        let v = decode_webkit_eval_value(res);
        match v["body"].as_str() {
            Some(body) => Ok((body.to_string(), v["base64"].as_bool().unwrap_or(false))),
            None => {
                let why = if v["tooLarge"].as_bool().unwrap_or(false) {
                    "the response body is too large to keep"
                } else {
                    "the response body is no longer available (page navigated, or from another frame)"
                };
                Err(EngineError::coded(ErrorCode::InvalidRequest, why.to_string(), false))
            }
        }
    }

    async fn set_extra_headers(&self, headers: BTreeMap<String, String>) -> Result<(), EngineError> {
        playright_protocol::validate_extra_headers(&headers)
            .map_err(|msg| EngineError::coded(ErrorCode::InvalidRequest, msg, false))?;
        if self.proxy.is_active() {
            self.proxy
                .set_page_extra_headers(&self.page_id, headers.clone())
                .await;
        }
        self.transport
            .call(
                "set_page_extra_headers",
                json!({
                    "page_id": self.page_id,
                    "headers": headers,
                }),
            )
            .await?;
        Ok(())
    }

    async fn eval_json(&self, script: &str, await_promise: bool) -> Result<Value, EngineError> {
        self.eval_in_world("page", script, await_promise).await
    }

    async fn eval_internal_json(&self, script: &str, await_promise: bool) -> Result<Value, EngineError> {
        self.eval_in_world("playright", script, await_promise).await
    }

    async fn set_allow_popups(&self, enabled: bool) -> Result<(), EngineError> {
        self.transport
            .call(
                "set_allow_popups",
                json!({ "page_id": self.page_id, "enabled": enabled }),
            )
            .await?;
        Ok(())
    }

    async fn extract_interactive(
        &self,
        full_page: bool,
        max_badges: usize,
    ) -> Result<Vec<InteractiveElementRaw>, EngineError> {
        let js = build_extract_interactive_stub_js(full_page, max_badges, true);
        let val = self.eval_in_world("playright", &js, false).await?;
        let items: Vec<InteractiveElementRaw> = serde_json::from_value(val).unwrap_or_default();
        Ok(items)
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
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let resolve_args_call = |css: Option<&str>, rn: Option<(&str, &str)>, tq: Option<&str>| {
            let css_json = serde_json::to_string(&css).unwrap_or_else(|_| "null".into());
            let role_json = serde_json::to_string(&rn.map(|(r, _)| r)).unwrap_or_else(|_| "null".into());
            let name_json = serde_json::to_string(&rn.map(|(_, n)| n)).unwrap_or_else(|_| "null".into());
            let text_json = serde_json::to_string(&tq).unwrap_or_else(|_| "null".into());
            format!("h.resolveSelector({css_json}, {role_json}, {name_json}, {text_json})")
        };
        let el_setup_js = if let Some(bnid) = backend_node_id {
            let fallback_js = match rebound_role_for_lost_node(role_name, fallback_css, text_query) {
                Some(rebound_role) => {
                    let role_pair = rebound_role.as_ref().map(|(r, n)| (r.as_str(), n.as_str()));
                    resolve_args_call(fallback_css, role_pair, text_query)
                }
                None => "(window.__prAmbiguousTarget = 0, null)".to_string(),
            };
            format!(
                r#"const __prById = (id) => {{
    const m = window.__pr_node_map;
    if (!m) return null;
    const entry = m.get(id);
    const node = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
    return (node && node.isConnected) ? node : null;
  }};
  const el = __prById({bnid}) || ({fallback_js});"#
            )
        } else {
            let resolve_js = resolve_args_call(fallback_css, role_name, text_query);
            format!("const el = ({resolve_js});")
        };
        let skip_frame_wait = !self.javascript_enabled;
        // See ChromiumPage::check_actionability: ambient motion gets one hit-test-only probe
        // once it has stayed unstable for the grace period.
        let unstable_grace = Duration::from_millis((timeout_ms / 2).min(750));
        let mut unstable_since: Option<tokio::time::Instant> = None;

        let mut last = ActionPointResult::NotFound;
        loop {
            let remaining_ms = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .as_millis() as u64;
            let lenient =
                !force && unstable_since.is_some_and(|since| since.elapsed() >= unstable_grace);
            let probe_gen = ACTIONABILITY_PROBE_GEN.fetch_add(1, Ordering::Relaxed);
            let js = format!(
                r#"(async () => {{
  const h = globalThis.__prDomHelpers;
  if (!h || h.v !== {DOM_HELPERS_VERSION}) return "{LOCATOR_RUNTIME_SENTINEL}";
  window.__pr_loc_target = null;
  window.__pr_loc_probe_gen = 0;
  {el_setup_js}
  if (!el) {{
    const n = window.__prAmbiguousTarget | 0;
    return n > 0 ? {{ status: 'ambiguous', count: n }} : {{ status: 'not_found' }};
  }}
  window.__pr_loc_target = el;
  window.__pr_loc_probe_gen = {probe_gen};
  return await h.checkActionability.call(el, {force}, {lenient}, {skip_frame_wait});
}})()"#
            );
            let probe = self
                .eval_in_world_with_timeout("playright", &js, true, remaining_ms.clamp(250, 5000))
                .await;
            // Only report `NotStable` on timeout when THIS probe actually resolved the element
            // before hanging inside `checkActionability` (frozen frames); a timeout before
            // resolution (or on a missing element) must not clobber `NotFound` into `NotStable`.
            if let Err(err) = &probe {
                if err.to_string().contains("timed out") {
                    let check_js = format!(
                        "window.__pr_loc_probe_gen === {probe_gen} && Boolean(window.__pr_loc_target && window.__pr_loc_target.isConnected)"
                    );
                    let target_resolved = self
                        .eval_in_world_with_timeout("playright", &check_js, false, 150)
                        .await
                        .ok()
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    last = actionability_after_timeout(last, target_resolved);
                }
            }
            if let Ok(val) = probe {
                if let Ok(res) = serde_json::from_value::<ActionPointResult>(val) {
                    if matches!(res, ActionPointResult::Ready { .. } | ActionPointResult::Ambiguous { .. }) {
                        return Ok(res);
                    }
                    if matches!(res, ActionPointResult::NotStable) {
                        unstable_since.get_or_insert_with(tokio::time::Instant::now);
                    } else {
                        unstable_since = None;
                    }
                    last = res;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(last);
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    async fn mouse_move(&self, x: f64, y: f64) -> Result<(), EngineError> {
        self.transport
            .call(
                "mouse_move",
                json!({ "page_id": self.page_id, "x": x, "y": y }),
            )
            .await?;
        Ok(())
    }

    async fn cancel_download(&self, download_id: &str) -> Result<(), EngineError> {
        self.transport
            .call(
                "cancel_download",
                json!({ "page_id": self.page_id, "download_id": download_id }),
            )
            .await?;
        Ok(())
    }

    async fn held_modifiers(&self) -> Vec<String> {
        match self
            .transport
            .call("held_modifiers", json!({ "page_id": self.page_id }))
            .await
        {
            Ok(v) => v["modifiers"]
                .as_array()
                .map(|a| a.iter().filter_map(|m| m.as_str().map(String::from)).collect())
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    async fn set_modifiers(&self, modifiers: &[String]) -> Result<(), EngineError> {
        let modifiers = playright_engine::resolve_modifiers(modifiers)?;
        self.transport
            .call(
                "set_modifiers",
                json!({ "page_id": self.page_id, "modifiers": modifiers }),
            )
            .await?;
        Ok(())
    }

    async fn mouse_move_steps(&self, x: f64, y: f64, steps: u32) -> Result<(), EngineError> {
        self.transport
            .call(
                "mouse_move",
                json!({ "page_id": self.page_id, "x": x, "y": y, "steps": steps.max(1) }),
            )
            .await?;
        Ok(())
    }

    async fn mouse_down(&self, button: MouseButton, click_count: u8) -> Result<(), EngineError> {
        self.mouse_button_op("mouse_down", button, click_count).await
    }

    async fn mouse_up(&self, button: MouseButton, click_count: u8) -> Result<(), EngineError> {
        self.mouse_button_op("mouse_up", button, click_count).await
    }

    /// WebKit has no input-injection call for wheel events at a page point (unlike CDP's
    /// `mouseWheel`), so the Swift helper folds `mouse_position` + `held_modifiers` + wheel
    /// dispatch into a single RPC round-trip (3 RTTs -> 1).
    async fn mouse_wheel(&self, delta_x: f64, delta_y: f64) -> Result<(), EngineError> {
        self.transport
            .call(
                "mouse_wheel",
                json!({
                    "page_id": self.page_id,
                    "delta_x": delta_x,
                    "delta_y": delta_y,
                    "wheel_shim_js": WHEEL_SHIM_JS,
                }),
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
        self.transport
            .call(
                "mouse_click",
                json!({
                    "page_id": self.page_id,
                    "x": x,
                    "y": y,
                    "button": btn,
                    "click_count": click_count,
                }),
            )
            .await?;
        Ok(())
    }

    async fn mouse_click_with_delay(
        &self,
        x: f64,
        y: f64,
        button: MouseButton,
        click_count: u8,
        delay_ms: u64,
    ) -> Result<(), EngineError> {
        if delay_ms == 0 {
            return self.mouse_click(x, y, button, click_count).await;
        }
        self.mouse_move(x, y).await?;
        for count in 1..=click_count.max(1) {
            self.mouse_down(button, count).await?;
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            self.mouse_up(button, count).await?;
        }
        Ok(())
    }

    async fn touchscreen_tap(&self, x: f64, y: f64) -> Result<(), EngineError> {
        // On macOS desktop WKWebView, synthesize touchstart/touchend on the hit element (when
        // TouchEvent/Event is available) and follow with a trusted left click unless touchstart
        // called preventDefault(), matching mobile touch-tap -> click semantics.
        let touch_js = format!(
            r#"(() => {{
  const el = document.elementFromPoint({x}, {y});
  if (!el) return false;
  let canceled = false;
  try {{
    const ev1 = new Event('touchstart', {{ bubbles: true, cancelable: true, composed: true }});
    canceled = !el.dispatchEvent(ev1);
    const ev2 = new Event('touchend', {{ bubbles: true, cancelable: true, composed: true }});
    el.dispatchEvent(ev2);
  }} catch (_) {{}}
  return canceled;
}})()"#
        );
        let prevented = self
            .eval_in_world("page", &touch_js, false)
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !prevented {
            self.mouse_click(x, y, MouseButton::Left, 1).await?;
        }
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

        let css_json = serde_json::to_string(&fallback_css).unwrap_or("null".into());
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
  {WEBKIT_RESOLVE_TARGET_EL_JS}
  const target = el || deepActive();
  if (!target) return false;
  window.__pr_loc_target = target;
  target.focus();
  {select_js}
  return true;
}})()"#
            );
            let _ = self.eval_in_world("playright", &prep_js, false).await;
            if clear && value.is_empty() {
                self.key_press("Backspace").await?;
            }
        }

        if !value.is_empty() {
            self.transport
                .call(
                    "insert_text",
                    json!({ "page_id": self.page_id, "text": value }),
                )
                .await?;
        }

        let val_json = serde_json::to_string(value).unwrap_or("\"\"".into());
        let settle_val_js = format!(
            r#"(() => {{
  const css = {css_json};
  const expected = {val_json};
  {WEBKIT_RESOLVE_TARGET_EL_JS}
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
        let _ = self.eval_in_world("playright", &settle_val_js, false).await;
        Ok(())
    }

    async fn type_text(&self, text: &str, delay_ms: u64) -> Result<(), EngineError> {
        for ch in text.chars() {
            let s = ch.to_string();
            if ch.is_ascii() {
                self.key_press(&s).await?;
            } else {
                self.transport
                    .call("insert_text", json!({ "page_id": self.page_id, "text": s }))
                    .await?;
            }
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
        }
        Ok(())
    }

    async fn key_press(&self, key_chord: &str) -> Result<(), EngineError> {
        self.transport
            .call(
                "key_press",
                json!({ "page_id": self.page_id, "key_chord": key_chord }),
            )
            .await?;
        Ok(())
    }

    async fn key_down(&self, key: &str) -> Result<(), EngineError> {
        self.transport
            .call("key_down", json!({ "page_id": self.page_id, "key": key }))
            .await?;
        Ok(())
    }

    async fn key_up(&self, key: &str) -> Result<(), EngineError> {
        self.transport
            .call("key_up", json!({ "page_id": self.page_id, "key": key }))
            .await?;
        Ok(())
    }

    async fn insert_text(&self, text: &str) -> Result<(), EngineError> {
        self.transport
            .call("insert_text", json!({ "page_id": self.page_id, "text": text }))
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
        let css_json = serde_json::to_string(&fallback_css).unwrap_or("null".into());
        let specs_json = serde_json::to_string(specs).unwrap_or("[]".into());
        let fallback_json = serde_json::to_string(fallback_values).unwrap_or("[]".into());
        let js = format!(
            r#"(() => {{
  const css = {css_json};
  {WEBKIT_RESOLVE_TARGET_EL_JS}
  if (!el) return {{ err: 'select element not found' }};
  try {{
    const selected = ({SELECT_OPTIONS_FN_JS}).call(el, {specs_json}, {fallback_json});
    return {{ ok: true, selected }};
  }} catch (e) {{
    return {{ err: e?.message || String(e) }};
  }}
}})()"#
        );
        let res = self.eval_in_world("playright", &js, false).await?;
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
        let css_json = serde_json::to_string(&fallback_css).unwrap_or("null".into());
        // The element is resolved once and kept: the state is then read from that same element,
        // as Playwright reads it from the handle it clicked, even if the page replaced it since
        // (a list re-rendered by the change handler).
        let js = format!(
            r#"(() => {{
  const css = {css_json};
  {WEBKIT_RESOLVE_TARGET_EL_JS}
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
        let cur = self.eval_in_world("playright", &js, false).await?;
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
        // As Playwright: the click must change the state. The synthesized click is delivered
        // asynchronously, so the state is polled for a while. One more click is tried only if
        // the element is still in the page with its state unchanged (a first event can be
        // swallowed by window activation); a replaced element is never clicked again.
        let mut detached = false;
        for _ in 0..2 {
            self.mouse_click(x, y, MouseButton::Left, 1).await?;
            for _ in 0..20 {
                let now = self.eval_in_world("playright", READ_KEPT, false).await?;
                if now.get("checked").and_then(|v| v.as_bool()) == Some(checked) {
                    return Ok(());
                }
                let still_there = now.get("connected").and_then(|v| v.as_bool()).unwrap_or(false);
                if !still_there {
                    detached = true;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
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
        let canonical_paths: Vec<PathBuf> = files
            .into_iter()
            .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
            .collect();
        let expected_files: Vec<Value> = canonical_paths
            .iter()
            .map(|p| {
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                let size = std::fs::metadata(p).ok().map(|m| m.len());
                json!({ "name": name, "size": size })
            })
            .collect();
        let paths: Vec<String> = canonical_paths
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();

        let css_json = serde_json::to_string(&fallback_css).unwrap_or("null".into());
        let paths_json = serde_json::to_string(&paths).unwrap_or_else(|_| "[]".into());
        let expected_json = serde_json::to_string(&expected_files).unwrap_or_else(|_| "[]".into());
        let rect_js = format!(
            r#"(() => {{
  const css = {css_json};
  {WEBKIT_RESOLVE_TARGET_EL_JS}
  if (!el) return null;
  const chain = [];
  let cur = el;
  while (cur) {{
    chain.push(cur);
    cur = cur.ownerDocument?.defaultView?.frameElement || null;
  }}
  chain.reverse();
  for (const node of chain) {{
    try {{ node.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }}); }} catch (_) {{}}
  }}
  const r = el.getBoundingClientRect();
  let left = r.left;
  let top = r.top;
  let width = r.width;
  let height = r.height;
  let doc = el.ownerDocument;
  while (doc && doc.defaultView && doc.defaultView.frameElement) {{
    const frEl = doc.defaultView.frameElement;
    const fr = frEl.getBoundingClientRect();
    const pWin = frEl.ownerDocument?.defaultView || window;
    const cs = pWin.getComputedStyle(frEl);
    const sx = frEl.offsetWidth > 0 ? fr.width / frEl.offsetWidth : 1;
    const sy = frEl.offsetHeight > 0 ? fr.height / frEl.offsetHeight : 1;
    const ox = fr.left + ((parseFloat(cs.borderLeftWidth) || 0) + (parseFloat(cs.paddingLeft) || 0)) * sx;
    const oy = fr.top + ((parseFloat(cs.borderTopWidth) || 0) + (parseFloat(cs.paddingTop) || 0)) * sy;
    left = ox + left * sx;
    top = oy + top * sy;
    width *= sx;
    height *= sy;
    doc = frEl.ownerDocument;
  }}
  const paths = {paths_json};
  const expected = {expected_json};
  const matchFiles = (fl, exp) => {{
    if (!fl || fl.length !== exp.length) return false;
    for (let i = 0; i < exp.length; i++) {{
      const f = fl[i];
      const e = exp[i];
      if (!f || f.name !== e.name) return false;
      if (e.size !== null && f.size !== e.size) return false;
    }}
    return true;
  }};
  const prevMap = (window.__pr_wk_upload_paths = window.__pr_wk_upload_paths || new WeakMap());
  const prevPaths = prevMap.get(el);
  const samePaths = Array.isArray(prevPaths)
    && prevPaths.length === paths.length
    && prevPaths.every((p, i) => p === paths[i]);
  const samePathReselect = samePaths && matchFiles(el.files, expected);

  window.__pr_wk_upload_cleanup?.();
  window.__pr_wk_upload_el = el;
  const gen = (window.__pr_wk_upload_gen = (window.__pr_wk_upload_gen || 0) + 1);
  window.__pr_wk_upload_done = 0;
  window.__pr_wk_upload_done_match = false;
  const root = el.getRootNode?.() || el.ownerDocument || window;
  const onChange = (e) => {{
    if (!e || e.target !== el || !e.isTrusted) return;
    window.__pr_wk_upload_done = gen;
    window.__pr_wk_upload_done_match = matchFiles(el.files, expected);
    try {{ root.removeEventListener('change', onChange, {{ capture: true }}); }} catch (_) {{}}
  }};
  root.addEventListener('change', onChange, {{ capture: true }});
  window.__pr_wk_upload_cleanup = () => {{
    try {{ root.removeEventListener('change', onChange, {{ capture: true }}); }} catch (_) {{}}
    window.__pr_wk_upload_cleanup = null;
  }};
  return {{
    left: left,
    x: left + width * 0.5,
    y: top + height * 0.5,
    w: width,
    h: height,
    gen: gen,
    same_path_reselect: samePathReselect
  }};
}})()"#
        );
        let box_val = self.eval_in_world("playright", &rect_js, false).await?;
        if box_val.is_null() {
            return Err(EngineError::coded(
                ErrorCode::ElementNotFound,
                "file input element not found",
                false,
            ));
        }

        let expected_len = paths.len();
        if expected_len == 0 {
            let clear_js = r#"(() => {
  window.__pr_wk_upload_cleanup?.();
  const el = window.__pr_wk_upload_el;
  if (!el) return;
  window.__pr_wk_upload_paths?.delete(el);
  const hadFiles = (el.files && el.files.length > 0) || !!el.value;
  el.value = '';
  if (hadFiles) {
    const win = el.ownerDocument?.defaultView || window;
    el.dispatchEvent(new win.Event('input', { bubbles: true, composed: true }));
    el.dispatchEvent(new win.Event('change', { bubbles: true }));
  }
})()"#;
            let _ = self.eval_in_world("playright", clear_js, false).await;
            return Ok(());
        }

        let gen = box_val["gen"].as_u64().unwrap_or(1);
        let same_path_reselect = box_val["same_path_reselect"].as_bool().unwrap_or(false);
        self.transport
            .call(
                "prepare_file_upload",
                json!({ "page_id": self.page_id, "files": paths, "gen": gen }),
            )
            .await?;

        let w = box_val["w"].as_f64().unwrap_or(0.0);
        let h = box_val["h"].as_f64().unwrap_or(0.0);
        if w >= 1.0 && h >= 1.0 {
            // Native `<input type="file">` only opens its file panel when clicked on the
            // "Choose File" button (~left side), not in the filename label area at 0.5 * width.
            let cx = box_val["left"]
                .as_f64()
                .map(|left| left + (w * 0.15).clamp(4.0, 24.0))
                .unwrap_or_else(|| box_val["x"].as_f64().unwrap_or(0.0));
            let cy = box_val["y"].as_f64().unwrap_or(0.0);
            self.mouse_click(cx, cy, MouseButton::Left, 1).await?;
        } else {
            let _ = self
                .eval_in_world("playright", "window.__pr_wk_upload_el?.click?.()", false)
                .await;
        }

        // Wait for WebKit's open panel handler + change event for THIS upload generation to apply
        // the new FileList (so replacing an existing selection never exits early on the old
        // `files.length`). If a coordinate click missed the native button, trigger `el.click()`
        // once as a deterministic fallback.
        let started_at = tokio::time::Instant::now();
        let upload_deadline = started_at + Duration::from_secs(5);
        let fallback_at = started_at + Duration::from_millis(600);
        let mut fallback_clicked = !(w >= 1.0 && h >= 1.0);
        let mut panel_triggered = false;
        let mut triggered_at: Option<tokio::time::Instant> = None;
        let probe_js = format!(
            r#"(() => {{
  const el = window.__pr_wk_upload_el;
  const fl = el && el.files;
  const exp = {expected_json};
  let filesMatch = !!fl && fl.length === exp.length;
  if (filesMatch) {{
    for (let i = 0; i < exp.length; i++) {{
      const f = fl[i];
      const e = exp[i];
      if (!f || f.name !== e.name || (e.size !== null && f.size !== e.size)) {{
        filesMatch = false;
        break;
      }}
    }}
  }}
  return {{
    len: fl ? fl.length : 0,
    done: window.__pr_wk_upload_done === {gen},
    done_match: window.__pr_wk_upload_done === {gen} && !!window.__pr_wk_upload_done_match,
    files_match: filesMatch
  }};
}})()"#
        );
        let applied_ok = loop {
            // Ask whether the panel fired BEFORE sampling the files, so the same-path shortcut
            // below only ever uses a file state read after the panel had run.
            if !panel_triggered {
                panel_triggered = self
                    .transport
                    .call(
                        "upload_panel_status",
                        json!({ "page_id": self.page_id, "gen": gen }),
                    )
                    .await
                    .ok()
                    .and_then(|v| v["triggered"].as_bool())
                    .unwrap_or(false);
                if panel_triggered {
                    triggered_at = Some(tokio::time::Instant::now());
                }
            }
            let st = self
                .eval_in_world("playright", &probe_js, false)
                .await
                .unwrap_or(Value::Null);
            let sampled_at = tokio::time::Instant::now();
            let applied = st["len"].as_u64().unwrap_or(0);
            let change_done = st["done"].as_bool().unwrap_or(false);
            let files_match = st["files_match"].as_bool().unwrap_or(false);
            let done_match = st["done_match"].as_bool().unwrap_or(false);
            if change_done && (files_match || done_match) {
                break true;
            }
            // Re-selecting the exact same path on WebKit triggers `runOpenPanelWith` without a
            // second `change` event once the FileList is already populated.
            if reselect_done(
                triggered_at,
                sampled_at,
                applied,
                expected_len as u64,
                same_path_reselect,
                files_match,
            ) {
                break true;
            }
            if tokio::time::Instant::now() >= upload_deadline {
                break false;
            }
            if !fallback_clicked && tokio::time::Instant::now() >= fallback_at {
                fallback_clicked = true;
                if !panel_triggered {
                    let _ = self
                        .eval_in_world("playright", "window.__pr_wk_upload_el?.click?.()", false)
                        .await;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        if !applied_ok {
            let _ = self
                .eval_in_world("playright", "window.__pr_wk_upload_cleanup?.()", false)
                .await;
            let _ = self
                .transport
                .call(
                    "prepare_file_upload",
                    json!({ "page_id": self.page_id, "files": Vec::<String>::new(), "gen": 0 }),
                )
                .await;
            return Err(EngineError::coded(
                ErrorCode::SettleTimeout,
                "WebKit file upload panel did not populate file input",
                true,
            ));
        }
        let commit_js = format!(
            r#"(() => {{
  window.__pr_wk_upload_cleanup?.();
  const el = window.__pr_wk_upload_el;
  if (el) {{
    const m = (window.__pr_wk_upload_paths = window.__pr_wk_upload_paths || new WeakMap());
    m.set(el, {paths_json});
  }}
}})()"#
        );
        let _ = self.eval_in_world("playright", &commit_js, false).await;
        Ok(())
    }

    async fn capture_frame(&self, opts: CaptureOptions) -> Result<CapturedFrame, EngineError> {
        let Some(mut cap) = self.capture_rgba_into_locked_slot(opts).await? else {
            return Err(EngineError::coded(
                ErrorCode::EngineUnavailable,
                "all WebKit SHM snapshot slots retired after prior timeouts".to_string(),
                true,
            ));
        };
        let pixels =
            ShmRingReader::read_locked_slot(&mut cap.slot_guard, &cap.shm_name, cap.byte_len)?;
        drop(cap.slot_guard);
        Ok(CapturedFrame::Rgba8 {
            pixels,
            width: cap.width,
            height: cap.height,
            css_width: cap.css_width,
            css_height: cap.css_height,
        })
    }

    async fn capture_rgba_zero_copy(
        &self,
        opts: CaptureOptions,
        visitor: BorrowedRgbaVisitor,
    ) -> Result<bool, EngineError> {
        let Some(mut cap) = self.capture_rgba_into_locked_slot(opts).await? else {
            return Ok(false);
        };
        tokio::task::spawn_blocking(move || {
            let pixels =
                ShmRingReader::borrow_locked_slot(&mut cap.slot_guard, &cap.shm_name, cap.byte_len)?;
            visitor(BorrowedRgbaFrame {
                pixels,
                width: cap.width,
                height: cap.height,
                css_width: cap.css_width,
                css_height: cap.css_height,
            })
        })
        .await
        .map_err(|e| EngineError::Internal(format!("zero-copy snapshot worker panicked: {e}")))??;
        Ok(true)
    }

    async fn wait_for_raf(&self, count: u8) -> Result<(), EngineError> {
        engine_shared::wait_for_raf_via_page(self, self.javascript_enabled, count).await
    }

    async fn settle_probe(
        &self,
        ignore_patterns: &[String],
    ) -> Result<SettleStateSnapshot, EngineError> {
        let globset = WK_SETTLE_GLOB_CACHE.get_or_build(ignore_patterns, build_ignore_globset);

        // The helper's answer is bounded and retried within `PROBE_BUDGET`: a loaded machine can
        // miss one deadline. Only a timeout counts as "did not answer"; a closed page is done.
        // Swift evaluates canonical `SETTLE_PROBE_JS` (including finite animation count) in 1 RTT.
        let outcome = probe_with_retry(PROBE_BUDGET, |limit| {
            self.transport.call_with_timeout(
                "settle_probe",
                json!({ "page_id": self.page_id }),
                limit,
            )
        })
        .await?;
        let (mut pending_descriptions, last_dom_mutation_ms, now_ms) =
            probe_state(&outcome, &globset);
        if self.proxy.is_active() && matches!(outcome, ProbeOutcome::Answer(_)) {
            let proxy_pending = self.proxy.in_flight_descriptions(&globset).await;
            pending_descriptions.extend(proxy_pending);
        }
        let finite_animations_running = probe_finite_animations(&outcome);

        Ok(SettleStateSnapshot {
            tracked_in_flight: pending_descriptions.len(),
            last_dom_mutation_ms,
            now_ms,
            pending_descriptions,
            finite_animations_running,
        })
    }

    fn subscribe_events(&self) -> broadcast::Receiver<EngineRawEvent> {
        self.events_tx.subscribe()
    }

    async fn committed_url(&self) -> Option<(String, u64)> {
        self.route_sink.lock().await.committed_url.clone()
    }

    async fn guard_hit_target(&self) -> Result<Option<Box<dyn HitGuard + '_>>, EngineError> {
        let installed = self
            .eval_internal_json(playright_engine::HIT_GUARD_INSTALL_JS, false)
            .await?;
        let dialogs = self.events_tx.subscribe();
        Ok((installed.as_str() == Some("installed"))
            .then(|| Box::new(WebKitHitGuard { page: self, dialogs }) as Box<dyn HitGuard + '_>))
    }

    fn navigation_signals(&self) -> Box<dyn NavigationSignals + '_> {
        Box::new(WebKitNavigationSignals {
            page: self,
            rx: self.events_tx.subscribe(),
            dialogs: self.events_tx.subscribe(),
        })
    }

    async fn apply_emulation(
        &self,
        color_scheme: Option<&str>,
        locale: Option<&str>,
        timezone_id: Option<&str>,
    ) -> Result<(), EngineError> {
        // WKWebView has no locale or timezone override: both are emulated by a page-world
        // user script (`emulation_shim.js`, which also propagates into dedicated Web Workers),
        // and `locale` is also forwarded to the Swift host to set `Accept-Language`.
        if self.proxy.is_active() && locale.is_some() {
            self.proxy.set_emulated_locale(locale).await;
        }
        let emulation_script = (locale.is_some() || timezone_id.is_some()).then(|| {
            fill_emulation_shim(EMULATION_SHIM_JS, locale, timezone_id)
        });
        let res = self
            .transport
            .call(
                "apply_emulation",
                json!({
                    "page_id": self.page_id,
                    "color_scheme": color_scheme,
                    "locale": locale,
                    "timezone_id": timezone_id,
                    "emulation_script": emulation_script,
                }),
            )
            .await;
        match res {
            Err(e) if timezone_id.is_some() => Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                e.to_string(),
                false,
            )),
            _ => Ok(()),
        }
    }

    async fn emulate_media(
        &self,
        media: Option<&str>,
        color_scheme: Option<&str>,
        reduced_motion: Option<&str>,
        forced_colors: Option<&str>,
        contrast: Option<&str>,
    ) -> Result<(), EngineError> {
        match media {
            None | Some("screen" | "print" | "null") => {}
            Some(v) => {
                return Err(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    format!("unknown media '{v}'"),
                    false,
                ));
            }
        }
        match color_scheme {
            None | Some("light" | "dark" | "no-preference" | "null") => {}
            Some(v) => {
                return Err(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    format!("unknown colorScheme '{v}'"),
                    false,
                ));
            }
        }
        match reduced_motion {
            None | Some("reduce" | "no-preference" | "null") => {}
            Some(v) => {
                return Err(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    format!("unknown reducedMotion '{v}'"),
                    false,
                ));
            }
        }
        match forced_colors {
            None | Some("active" | "none" | "null") => {}
            Some(v) => {
                return Err(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    format!("unknown forcedColors '{v}'"),
                    false,
                ));
            }
        }
        match contrast {
            None | Some("more" | "no-preference" | "null") => {}
            Some(v) => {
                return Err(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    format!("unknown contrast '{v}'"),
                    false,
                ));
            }
        }

        let css_features_touched =
            reduced_motion.is_some() || forced_colors.is_some() || contrast.is_some();
        let (state, had_css_overrides) = {
            let mut guard = self.media_emulation.lock().await;
            let had = guard.has_css_feature_overrides();
            guard.apply(media, None, reduced_motion, forced_colors, contrast);
            (guard.clone(), had)
        };

        let color_scheme_wire = match color_scheme {
            Some("light") => Some("light"),
            Some("dark") => Some("dark"),
            Some("null") | Some("no-preference") => Some("system"),
            _ => None,
        };
        let has_css_overrides = state.has_css_feature_overrides();
        let media_emulation_script = (has_css_overrides || (css_features_touched && had_css_overrides))
            .then(|| {
                fill_media_emulation_shim(
                    MEDIA_EMULATION_SHIM_JS,
                    state.reduced_motion.as_deref(),
                    state.forced_colors.as_deref(),
                    state.contrast.as_deref(),
                )
            });

        self.transport
            .call(
                "emulate_media",
                json!({
                    "page_id": self.page_id,
                    "media": state.media,
                    "media_updated": media.is_some(),
                    "color_scheme": color_scheme_wire,
                    "media_emulation_script": media_emulation_script,
                    "persist_media_emulation_script": has_css_overrides,
                }),
            )
            .await?;
        Ok(())
    }

    async fn resolve_strict_locator_for_action(
        &self,
        chain: &LocatorChain,
        mode: LocatorMode,
        timeout_ms: u64,
        position: Option<(f64, f64)>,
    ) -> Result<ActionPointResult, EngineError> {
        let val = if !self.javascript_enabled {
            match engine_shared::poll_strict_locator_js_disabled(
                chain,
                mode,
                timeout_ms,
                position,
                Self::is_eval_interrupted_by_nav,
                |script| async move {
                    self.eval_in_world_with_timeout("playright", &script, true, 5_000)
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
                .eval_with_nav_retry("playright", timeout_ms, true, |rem| {
                    build_resolve_strict_locator_js(chain, mode, rem, position)
                })
                .await
            {
                Ok(v) => v,
                Err(err) if Self::is_eval_interrupted_by_nav(&err) => {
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
        if matches!(query, LocatorQueryKind::PageUrl) {
            return Ok(Value::String(self.current_url().await?));
        }
        if matches!(query, LocatorQueryKind::PageTitle) {
            return Ok(Value::String(self.current_title().await?));
        }
        // A user function runs in the page's own world (it must see the page's globals, as on
        // Chromium) and exactly once: re-running it after a navigation would repeat its side
        // effects.
        let user_fn = matches!(
            query,
            LocatorQueryKind::Evaluate { .. } | LocatorQueryKind::EvaluateAll { .. }
        );
        let evaluated = if !self.javascript_enabled {
            let world = if user_fn { "page" } else { "playright" };
            engine_shared::poll_query_locator_js_disabled(
                chain,
                query,
                timeout_ms,
                Self::is_eval_interrupted_by_nav,
                |script| async move {
                    self.eval_in_world_with_timeout(world, &script, true, 5_000)
                        .await
                },
            )
            .await
        } else if user_fn {
            let script = build_query_locator_js(chain, query, timeout_ms);
            self.eval_in_world_with_timeout("page", &script, true, timeout_ms.saturating_add(5_000))
                .await
        } else {
            self.eval_with_nav_retry("playright", timeout_ms, true, |rem| {
                build_query_locator_js(chain, query, rem)
            })
            .await
        };
        let val = match evaluated {
            Ok(v) => v,
            Err(err) if Self::is_eval_interrupted_by_nav(&err) => {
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
        if !self.javascript_enabled {
            return engine_shared::poll_locator_assertion_js_disabled(
                chain,
                assertion,
                negate,
                timeout_ms,
                Self::is_eval_interrupted_by_nav,
                |script| async move {
                    self.eval_in_world_with_timeout("playright", &script, true, 5_000)
                        .await
                },
            )
            .await;
        }
        let val = match self
            .eval_with_nav_retry("playright", timeout_ms, true, |rem| {
                build_assert_locator_js(chain, assertion, negate, rem)
            })
            .await
        {
            Ok(v) => v,
            Err(err) if Self::is_eval_interrupted_by_nav(&err) => {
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
            |script| async move {
                self.eval_in_world_with_timeout("playright", &script, false, 1_000)
                    .await
            },
            |rs_is_loading| async move {
                match self.current_url_title_loading().await {
                    Ok((_, _, wk_loading)) => Ok(wk_loading || rs_is_loading),
                    Err(err) if matches!(err, EngineError::Disconnected(_)) => Err(err),
                    Err(_) => Ok(rs_is_loading),
                }
            },
            || async { None },
        )
        .await
    }

    async fn target_is_secret(
        &self,
        _backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
    ) -> Result<bool, EngineError> {
        let css_json = serde_json::to_string(&fallback_css).unwrap_or("null".into());
        let js = format!(
            r#"(() => {{
  const css = {css_json};
  {WEBKIT_RESOLVE_TARGET_EL_JS}
  if (!el) return null;
  return {pred}(el);
}})()"#,
            pred = playright_engine::dom_js::SECRET_FIELD_FN_JS
        );
        let val = self.eval_in_world("playright", &js, false).await?;
        val.as_bool().ok_or_else(|| {
            EngineError::coded(
                ErrorCode::ElementNotFound,
                "action target is gone".to_string(),
                false,
            )
        })
    }

    async fn extract_resilient_ts_locator(
        &self,
        _backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
    ) -> Result<Option<String>, EngineError> {
        let css_json = serde_json::to_string(&fallback_css).unwrap_or("null".into());
        let js = format!(
            r#"(() => {{
  const css = {css_json};
  {WEBKIT_RESOLVE_TARGET_EL_JS}
  if (!el) return null;
  return ({EXTRACT_RESILIENT_SELECTOR_STUB_FN_JS}).call(el, css);
}})()"#
        );
        let val = self.eval_in_world("playright", &js, false).await?;
        Ok(val.as_str().map(ToString::to_string).or_else(|| {
            fallback_css.map(|c| {
                format!(
                    "page.locator({})",
                    serde_json::to_string(c).unwrap_or_default()
                )
            })
        }))
    }

    async fn set_fetch_patterns(&self, patterns: Vec<String>) -> Result<(), EngineError> {
        if patterns.is_empty() {
            let drained: Vec<InterceptedRequestPayload> = {
                let mut guard = self.route_sink.lock().await;
                guard.intercept_queue.drain(..).collect()
            };
            for item in drained {
                let _ = self
                    .resolve_route_intercept(
                        &item.intercept_id,
                        RouteResolution::Continue {
                            url: None,
                            method: None,
                            headers: None,
                            post_data_base64: None,
                        },
                    )
                    .await;
            }
        }
        if self.proxy.is_active() {
            self.proxy.set_page_patterns(&self.page_id, patterns.clone()).await;
        }
        self.transport
            .call(
                "set_fetch_patterns",
                json!({ "page_id": self.page_id, "patterns": patterns }),
            )
            .await?;
        Ok(())
    }

    async fn poll_route_intercept(
        &self,
        timeout_ms: u64,
    ) -> Result<Option<InterceptedRequestPayload>, EngineError> {
        poll_sink_queue(
            &self.route_sink,
            timeout_ms,
            |s| &s.intercept_notify,
            |s| &mut s.intercept_queue,
        )
        .await
    }

    async fn resolve_route_intercept(
        &self,
        intercept_id: &str,
        resolution: RouteResolution,
    ) -> Result<(), EngineError> {
        if self.proxy.resolve_route(intercept_id, resolution.clone()).await {
            return Ok(());
        }
        let res_payload = match resolution {
            RouteResolution::Fulfill {
                status,
                headers,
                body_base64,
            } => json!({
                "resolution": "fulfill",
                "status": status,
                "headers": headers,
                "body_base64": body_base64,
            }),
            RouteResolution::Abort { error_reason } => json!({
                "resolution": "abort",
                "error_reason": error_reason,
            }),
            RouteResolution::Continue {
                url,
                method,
                headers,
                post_data_base64,
            } => json!({
                "resolution": "continue",
                "url": url,
                "method": method,
                "headers": headers,
                "post_data_base64": post_data_base64,
            }),
        };

        let _ = self
            .transport
            .call(
                "resolve_route_intercept",
                json!({
                    "page_id": self.page_id,
                    "intercept_id": intercept_id,
                    "resolution": res_payload,
                }),
            )
            .await;
        Ok(())
    }

    async fn expose_binding(&self, name: &str) -> Result<(), EngineError> {
        self.transport
            .call(
                "expose_binding",
                json!({
                    "page_id": self.page_id,
                    "name": name,
                }),
            )
            .await?;
        Ok(())
    }

    async fn poll_exposed_binding(
        &self,
        timeout_ms: u64,
    ) -> Result<Option<ExposedBindingCallPayload>, EngineError> {
        poll_sink_queue(
            &self.route_sink,
            timeout_ms,
            |s| &s.binding_notify,
            |s| &mut s.binding_queue,
        )
        .await
    }

    async fn resolve_exposed_binding(
        &self,
        call_id: &str,
        result: Option<serde_json::Value>,
        has_result: bool,
        error: Option<&str>,
        error_stack: Option<&str>,
    ) -> Result<(), EngineError> {
        let mut params = json!({
            "page_id": self.page_id,
            "call_id": call_id,
            "has_result": has_result,
        });
        if let Some(v) = result {
            params["result"] = v;
        }
        if let Some(e) = error {
            params["error"] = json!(e);
        }
        if let Some(s) = error_stack {
            params["error_stack"] = json!(s);
        }
        let _ = self.transport.call("resolve_binding", params).await;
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
        self.transport
            .call(
                "mouse_drag",
                json!({
                    "page_id": self.page_id,
                    "sx": sx,
                    "sy": sy,
                    "tx": tx,
                    "ty": ty,
                    "steps": steps,
                }),
            )
            .await?;
        Ok(())
    }

    async fn set_dialog_interception(&self, enabled: bool) -> Result<(), EngineError> {
        if !enabled {
            self.route_sink.lock().await.dialog_queue.clear();
        }
        self.transport
            .call(
                "set_dialog_interception",
                json!({ "page_id": self.page_id, "enabled": enabled }),
            )
            .await?;
        Ok(())
    }

    async fn poll_dialog(
        &self,
        timeout_ms: u64,
    ) -> Result<Option<InterceptedDialogPayload>, EngineError> {
        poll_sink_queue(
            &self.route_sink,
            timeout_ms,
            |s| &s.dialog_notify,
            |s| &mut s.dialog_queue,
        )
        .await
    }

    async fn resolve_dialog(
        &self,
        dialog_id: &str,
        accept: bool,
        prompt_text: Option<&str>,
    ) -> Result<(), EngineError> {
        let _ = self
            .transport
            .call(
                "resolve_dialog",
                json!({
                    "page_id": self.page_id,
                    "dialog_id": dialog_id,
                    "accept": accept,
                    "prompt_text": prompt_text,
                }),
            )
            .await;
        Ok(())
    }

    async fn list_frames(&self) -> Result<Vec<FrameInfo>, EngineError> {
        let res = self
            .transport
            .call_with_timeout(
                "list_frames",
                json!({ "page_id": self.page_id }),
                Duration::from_secs(5),
            )
            .await?;
        let frames: Vec<FrameInfo> = serde_json::from_value(res["frames"].clone()).unwrap_or_default();
        Ok(frames)
    }

    async fn eval_in_frame(
        &self,
        frame_id: &str,
        expression: &str,
        await_promise: bool,
        timeout_ms: Option<u64>,
    ) -> Result<Value, EngineError> {
        let total_ms = timeout_ms.unwrap_or(if await_promise { 20_000 } else { 5_000 });
        let res = self
            .transport
            .call_with_timeout(
                "eval_in_frame",
                json!({
                    "page_id": self.page_id,
                    "frame_id": frame_id,
                    "script": expression,
                    "await_promise": await_promise,
                    "timeout_ms": total_ms,
                }),
                Duration::from_millis(total_ms.saturating_add(2_000)),
            )
            .await?;
        Ok(decode_webkit_eval_value(res))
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
            playright_protocol::validate_referer_header(r)
                .map_err(|msg| EngineError::coded(ErrorCode::InvalidRequest, msg, false))?;
        }
        let total_ms = timeout_ms.unwrap_or(30_000);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(total_ms);
        let mut events_rx = self.subscribe_events();
        let nav_ref_id = if self.proxy.is_active() {
            if let Some(r) = referer.filter(|s| !s.is_empty()) {
                Some(
                    self.proxy
                        .register_nav_referer(Some(&self.page_id), url, r)
                        .await,
                )
            } else {
                None
            }
        } else {
            None
        };
        let mut params = json!({
            "page_id": self.page_id,
            "frame_id": frame_id,
            "url": url,
            "timeout_ms": total_ms,
        });
        if let Some(r) = referer.filter(|s| !s.is_empty()) {
            params["referer"] = json!(r);
        }
        let call_res = self
            .transport
            .call_with_timeout(
                "navigate_frame",
                params,
                Duration::from_millis(total_ms.saturating_add(2_000)),
            )
            .await;
        if let Err(err) = call_res {
            if let Some(id) = nav_ref_id {
                self.proxy.clear_nav_referer(id).await;
            }
            return Err(err);
        }

        let target_state = wait_until.unwrap_or("load");
        let wait_res: Result<(), EngineError> = async {
            if target_state != "commit" {
                // Wait for the incoming document to report `frame_navigated` before polling
                // `document.readyState`, so we never read `"complete"` from the outgoing document.
                loop {
                    match tokio::time::timeout_at(deadline, events_rx.recv()).await {
                        Ok(Ok(EngineRawEvent::Telemetry(TelemetryEventKind::FrameNavigated {
                            frame_id: fid,
                            ..
                        }))) if fid == frame_id => break,
                        Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                        Ok(Err(broadcast::error::RecvError::Closed)) => break,
                        Err(_) => {
                            return Err(EngineError::coded(
                                ErrorCode::NavigationTimeout,
                                format!("frame.goto({url}) timed out after {total_ms}ms"),
                                true,
                            ));
                        }
                    }
                }
                let remaining = deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .as_millis() as u64;
                self.wait_for_frame_load_state(frame_id, target_state, Some(remaining.max(100)))
                    .await?;
            }
            Ok(())
        }
        .await;
        if let Some(id) = nav_ref_id {
            self.proxy.clear_nav_referer(id).await;
        }
        wait_res?;
        let frames = self.list_frames().await.unwrap_or_default();
        let final_url = frames
            .into_iter()
            .find(|f| f.frame_id == frame_id)
            .map(|f| f.url)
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
            let probe_ms = remaining.clamp(100, 2_000);

            if let Ok(Value::String(ready)) = self
                .eval_in_frame(frame_id, "document.readyState", false, Some(probe_ms))
                .await
            {
                let reached = match state {
                    "domcontentloaded" => ready == "interactive" || ready == "complete",
                    "load" => ready == "complete",
                    "networkidle" => {
                        if ready == "complete" {
                            let is_idle = match self
                                .transport
                                .call_with_timeout(
                                    "settle_probe",
                                    json!({ "page_id": self.page_id }),
                                    Duration::from_millis(probe_ms.min(500)),
                                )
                                .await
                            {
                                Ok(probe) => probe["pending"]
                                    .as_array()
                                    .is_some_and(|pending| pending.is_empty()),
                                Err(_) => false,
                            };
                            if is_idle {
                                let since = *idle_since.get_or_insert_with(tokio::time::Instant::now);
                                since.elapsed() >= Duration::from_millis(500)
                            } else {
                                idle_since = None;
                                false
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
        let target_frame = frame_id.filter(|f| !f.is_empty());
        let frame_json = json!(target_frame);
        let args_json = serde_json::to_string(args).unwrap_or_else(|_| "[]".to_string());
        let await_kw = if await_promise { "await " } else { "" };
        let invoke = if args.is_empty() {
            format!("const __val = {await_kw}({expression});")
        } else {
            format!(
                "const __resolved = __prResolveArgs({args_json});\n\
                 const __fn = ({expression});\n\
                 const __val = {await_kw}__fn(...__resolved);"
            )
        };
        let finish = if return_by_value {
            "return __prSerializeReturn(__val);".to_string()
        } else {
            format!("return JSON.stringify(__prAlloc(__val, {frame_json}));")
        };
        let runtime = self.wk_handle_runtime_js();
        let script = format!(
            "(async () => {{\n{runtime}\n{invoke}\n{finish}\n}})()"
        );
        let parsed = self
            .run_wk_handle_js(&script, true, target_frame, timeout_ms)
            .await?;
        if !return_by_value {
            if let Some(hid) = parsed["handle_id"].as_str() {
                self.track_wk_handle(hid.to_string(), target_frame.map(String::from))
                    .await;
            }
        }
        Ok(parsed)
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
        let owner_frame = self.lookup_wk_handle_frame(handle_id).await;
        let frame_json = json!(owner_frame.as_deref());
        let hid_json = json!(handle_id);
        let args_json = serde_json::to_string(args).unwrap_or_else(|_| "[]".to_string());
        let await_kw = if await_promise { "await " } else { "" };
        let finish = if return_by_value {
            "return __prSerializeReturn(__val);".to_string()
        } else {
            format!("return JSON.stringify(__prAlloc(__val, {frame_json}));")
        };
        let runtime = self.wk_handle_runtime_js();
        let script = format!(
            "(async () => {{\n\
             {runtime}\n\
             if (!__prReg.map.has({hid_json})) {{\n\
               throw new Error('JSHandle is disposed or from another execution context');\n\
             }}\n\
             const __target = __prReg.map.get({hid_json});\n\
             const __resolved = __prResolveArgs({args_json});\n\
             const __fn = ({function_declaration});\n\
             const __val = {await_kw}__fn.apply(__target, __resolved);\n\
             {finish}\n\
             }})()"
        );
        let parsed = self
            .run_wk_handle_js(&script, true, owner_frame.as_deref(), timeout_ms)
            .await?;
        if !return_by_value {
            if let Some(hid) = parsed["handle_id"].as_str() {
                self.track_wk_handle(hid.to_string(), owner_frame).await;
            }
        }
        Ok(parsed)
    }

    async fn get_handle_properties(
        &self,
        handle_id: &str,
    ) -> Result<Vec<HandlePropertyEntry>, EngineError> {
        let owner_frame = self.lookup_wk_handle_frame(handle_id).await;
        let frame_json = json!(owner_frame.as_deref());
        let hid_json = json!(handle_id);
        let runtime = self.wk_handle_runtime_js();
        let script = format!(
            "(() => {{\n\
             {runtime}\n\
             if (!__prReg.map.has({hid_json})) {{\n\
               throw new Error('JSHandle is disposed or from another execution context');\n\
             }}\n\
             const __target = __prReg.map.get({hid_json});\n\
             const __out = [];\n\
             if (__target !== null && (typeof __target === 'object' || typeof __target === 'function')) {{\n\
               for (const __k of Object.keys(__target)) {{\n\
                 __out.push({{ name: __k, descriptor: __prAlloc(__target[__k], {frame_json}) }});\n\
               }}\n\
             }}\n\
             return JSON.stringify(__out);\n\
             }})()"
        );
        let parsed = self
            .run_wk_handle_js(&script, false, owner_frame.as_deref(), Some(10_000))
            .await?;
        let entries: Vec<HandlePropertyEntry> = serde_json::from_value(parsed).map_err(|e| {
            EngineError::Internal(format!("failed to decode WebKit handle properties: {e}"))
        })?;
        for entry in &entries {
            if let Some(hid) = entry.descriptor.handle_id.as_ref() {
                self.track_wk_handle(hid.clone(), owner_frame.clone()).await;
            }
        }
        Ok(entries)
    }

    async fn release_handle(&self, handle_id: &str) -> Result<(), EngineError> {
        let owner_frame = {
            let mut reg = self.handles.lock().await;
            reg.order.retain(|id| id != handle_id);
            reg.handles.remove(handle_id).flatten()
        };
        let hid_json = json!(handle_id);
        let key_json = json!(&self.handle_registry_key);
        let script = format!(
            "(() => {{\n\
             const sym = Symbol.for({key_json});\n\
             const reg = globalThis[sym];\n\
             if (reg && reg.map) reg.map.delete({hid_json});\n\
             return 'ok';\n\
             }})()"
        );
        let _ = self
            .eval_in_frame(
                owner_frame.as_deref().unwrap_or("main"),
                &script,
                false,
                Some(2_000),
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
        let desc: RemoteHandleDescriptor = serde_json::from_value(val).map_err(|e| {
            EngineError::Internal(format!("failed to decode WebKit handle descriptor: {e}"))
        })?;
        if desc.handle_id.is_none()
            || !desc.is_element
            || desc.subtype.as_deref() == Some("null")
            || desc.js_type == "undefined"
        {
            if let Some(hid) = desc.handle_id.as_deref() {
                let _ = self.release_handle(hid).await;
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
        let (target_frame, body) = if let Some(chain) = locator {
            let expr = build_query_chain_all_js(chain);
            (
                frame_id.filter(|f| !f.is_empty()).map(String::from),
                format!("const __list = ({expr});"),
            )
        } else if let Some(parent_id) = parent_handle_id {
            let owner = self.lookup_wk_handle_frame(parent_id).await;
            let fn_decl = build_query_selector_on_this_fn(selector, true);
            let pid_json = json!(parent_id);
            (
                owner,
                format!(
                    "if (!__prReg.map.has({pid_json})) throw new Error('JSHandle is disposed or from another execution context');\n\
                     const __parent = __prReg.map.get({pid_json});\n\
                     const __list = ({fn_decl}).call(__parent);"
                ),
            )
        } else {
            let expr = build_query_selector_js(selector, true);
            (
                frame_id.filter(|f| !f.is_empty()).map(String::from),
                format!("const __list = ({expr});"),
            )
        };
        let frame_json = json!(target_frame.as_deref());
        let runtime = self.wk_handle_runtime_js();
        let script = format!(
            "(() => {{\n\
             {runtime}\n\
             {body}\n\
             const __out = [];\n\
             if (Array.isArray(__list)) {{\n\
               for (const __el of __list) {{\n\
                 if (__el && __el.nodeType === 1) {{\n\
                   __out.push(__prAlloc(__el, {frame_json}));\n\
                 }}\n\
               }}\n\
             }}\n\
             return JSON.stringify(__out);\n\
             }})()"
        );
        let parsed = self
            .run_wk_handle_js(&script, false, target_frame.as_deref(), Some(10_000))
            .await?;
        let descs: Vec<RemoteHandleDescriptor> = serde_json::from_value(parsed).map_err(|e| {
            EngineError::Internal(format!("failed to decode WebKit handle list: {e}"))
        })?;
        for d in &descs {
            if let Some(hid) = d.handle_id.as_ref() {
                self.track_wk_handle(hid.clone(), target_frame.clone()).await;
            }
        }
        Ok(descs)
    }
}

const WK_HANDLE_RUNTIME_BODY_JS: &str = r#"
const __prSerializeReturn = (val) => {
  if (val === undefined) return JSON.stringify({ value: null, undefined: true });
  if (typeof val === 'number') {
    if (Object.is(val, -0)) return JSON.stringify({ value: null, undefined: false, unserializable_value: '-0' });
    if (Number.isNaN(val)) return JSON.stringify({ value: null, undefined: false, unserializable_value: 'NaN' });
    if (val === Infinity) return JSON.stringify({ value: null, undefined: false, unserializable_value: 'Infinity' });
    if (val === -Infinity) return JSON.stringify({ value: null, undefined: false, unserializable_value: '-Infinity' });
  }
  if (typeof val === 'bigint') {
    return JSON.stringify({ value: null, undefined: false, unserializable_value: val.toString() + 'n' });
  }
  return JSON.stringify({ value: val, undefined: false });
};
const __prAlloc = (val, frameId) => {
  const t = typeof val;
  if (val === null) {
    return { handle_id: null, is_element: false, js_type: 'object', subtype: 'null', preview: 'JSHandle@null', value: null, frame_id: frameId ?? null };
  }
  if (val === undefined) {
    return { handle_id: null, is_element: false, js_type: 'undefined', preview: 'JSHandle@undefined', frame_id: frameId ?? null };
  }
  if (t === 'number') {
    if (Object.is(val, -0)) return { handle_id: null, is_element: false, js_type: 'number', preview: 'JSHandle@-0', unserializable_value: '-0', frame_id: frameId ?? null };
    if (Number.isNaN(val)) return { handle_id: null, is_element: false, js_type: 'number', preview: 'JSHandle@NaN', unserializable_value: 'NaN', frame_id: frameId ?? null };
    if (val === Infinity) return { handle_id: null, is_element: false, js_type: 'number', preview: 'JSHandle@Infinity', unserializable_value: 'Infinity', frame_id: frameId ?? null };
    if (val === -Infinity) return { handle_id: null, is_element: false, js_type: 'number', preview: 'JSHandle@-Infinity', unserializable_value: '-Infinity', frame_id: frameId ?? null };
    return { handle_id: null, is_element: false, js_type: 'number', preview: 'JSHandle@' + String(val), value: val, frame_id: frameId ?? null };
  }
  if (t === 'boolean' || t === 'string') {
    return { handle_id: null, is_element: false, js_type: t, preview: 'JSHandle@' + String(val), value: val, frame_id: frameId ?? null };
  }
  if (t === 'bigint') {
    const s = val.toString() + 'n';
    return { handle_id: null, is_element: false, js_type: 'bigint', preview: 'JSHandle@' + s, unserializable_value: s, frame_id: frameId ?? null };
  }
  while (__prReg.map.size >= __prReg.max) {
    const oldest = __prReg.map.keys().next().value;
    __prReg.map.delete(oldest);
  }
  const id = 'wk-h-' + (++__prReg.seq) + '-' + Math.random().toString(36).slice(2, 8);
  __prReg.map.set(id, val);
  const isEl = t === 'object' && val !== null && val.nodeType === 1;
  const subtype = isEl || (t === 'object' && typeof val.nodeType === 'number')
    ? 'node'
    : Array.isArray(val) ? 'array'
    : val instanceof RegExp ? 'regexp'
    : val instanceof Date ? 'date'
    : val instanceof Map ? 'map'
    : val instanceof Set ? 'set'
    : val instanceof Error ? 'error'
    : null;
  let preview;
  if (isEl) {
    preview = 'JSHandle@' + String(val.localName || val.tagName || 'node').toLowerCase() + (val.id ? '#' + val.id : '');
  } else if (Array.isArray(val)) {
    preview = 'JSHandle@Array(' + val.length + ')';
  } else if (t === 'function') {
    preview = 'JSHandle@function';
  } else {
    const ctor = val && val.constructor && val.constructor.name ? val.constructor.name : t;
    preview = 'JSHandle@' + ctor;
  }
  return { handle_id: id, is_element: isEl, js_type: t, subtype, preview, frame_id: frameId ?? null };
};
const __prResolveArgs = (specs) => specs.map((spec) => {
  if (spec.kind === 'undefined') return undefined;
  if (spec.kind === 'handle') {
    if (!__prReg.map.has(spec.handle_id)) {
      throw new Error('JSHandle is disposed or from another execution context');
    }
    return __prReg.map.get(spec.handle_id);
  }
  return spec.value;
});
"#;

impl WebKitPage {
    fn wk_handle_runtime_js(&self) -> String {
        let key_json = json!(&self.handle_registry_key);
        format!(
            "const __prReg = (() => {{\n\
             const sym = Symbol.for({key_json});\n\
             if (!globalThis[sym]) {{\n\
               Object.defineProperty(globalThis, sym, {{\n\
                 value: {{ map: new Map(), seq: 0, max: 2048 }},\n\
                 enumerable: false,\n\
                 configurable: false,\n\
                 writable: false,\n\
               }});\n\
             }}\n\
             return globalThis[sym];\n\
             }})();\n\
             {WK_HANDLE_RUNTIME_BODY_JS}"
        )
    }

    async fn run_wk_handle_js(
        &self,
        script: &str,
        await_promise: bool,
        frame_id: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Result<Value, EngineError> {
        let target = frame_id.filter(|f| !f.is_empty()).unwrap_or("main");
        let raw = self
            .eval_in_frame(target, script, await_promise, timeout_ms)
            .await?;
        if let Some(s) = raw.as_str() {
            serde_json::from_str(s).map_err(|e| {
                EngineError::coded(
                    ErrorCode::ScriptEvaluationError,
                    format!("failed to decode WebKit handle result: {e}"),
                    false,
                )
            })
        } else {
            Ok(raw)
        }
    }

    async fn track_wk_handle(&self, handle_id: String, frame_id: Option<String>) {
        let mut reg = self.handles.lock().await;
        if !reg.handles.contains_key(&handle_id) {
            while reg.handles.len() >= WK_MAX_TRACKED_HANDLES {
                let Some(old_id) = reg.order.pop_front() else {
                    break;
                };
                reg.handles.remove(&old_id);
            }
            reg.order.push_back(handle_id.clone());
        }
        reg.handles.insert(handle_id, frame_id);
    }

    async fn lookup_wk_handle_frame(&self, handle_id: &str) -> Option<String> {
        let reg = self.handles.lock().await;
        reg.handles.get(handle_id).cloned().flatten()
    }

    async fn clear_tracked_handles(&self) {
        let mut reg = self.handles.lock().await;
        reg.handles.clear();
        reg.order.clear();
    }
}

/// Reported as pending when the settle probe never answered. The daemon words it as the probe.
pub(crate) const PROBE_UNAVAILABLE: &str = "PROBE settle probe did not answer";
/// Total time the settle probe may spend on its attempts (one call may take up to 500 ms).
const PROBE_BUDGET: Duration = Duration::from_millis(1000);

#[derive(Debug)]
enum ProbeOutcome {
    Answer(Value),
    /// Every attempt timed out.
    Unanswered,
    /// The page (or the helper) is gone: nothing is pending any more.
    PageGone,
}

fn is_page_gone(e: &EngineError) -> bool {
    match e {
        EngineError::Disconnected(_) => true,
        EngineError::Coded { code: ErrorCode::ScriptEvaluationError, message, .. } => {
            message.contains("page not found")
        }
        _ => false,
    }
}

fn is_timeout(e: &EngineError) -> bool {
    matches!(e, EngineError::Coded { code: ErrorCode::NavigationTimeout, .. })
}

/// Run the settle probe, retrying timeouts within `budget`. A closed page is `PageGone`; any
/// other error propagates.
async fn probe_with_retry<F, Fut>(budget: Duration, mut call: F) -> Result<ProbeOutcome, EngineError>
where
    F: FnMut(Duration) -> Fut,
    Fut: std::future::Future<Output = Result<Value, EngineError>>,
{
    let started = tokio::time::Instant::now();
    loop {
        let left = budget.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Ok(ProbeOutcome::Unanswered);
        }
        match call(left.min(Duration::from_millis(500))).await {
            Ok(v) => {
                // The helper's own fallback when the page script failed.
                return Ok(if v["probe_failed"].as_bool().unwrap_or(false) {
                    ProbeOutcome::Unanswered
                } else {
                    ProbeOutcome::Answer(v)
                });
            }
            Err(e) if is_page_gone(&e) => return Ok(ProbeOutcome::PageGone),
            Err(e) if is_timeout(&e) => {}
            Err(e) => return Err(e),
        }
    }
}

fn extract_probe_timing(res: &Value) -> Cow<'_, Value> {
    if let Some(obj) = res.get("timing").filter(|v| v.is_object()) {
        Cow::Borrowed(obj)
    } else if let Some(parsed) = res["timing_json"]
        .as_str()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
    {
        Cow::Owned(parsed)
    } else {
        Cow::Owned(json!({ "last": 0.0, "now": 1000.0 }))
    }
}

/// (pending descriptions, last DOM mutation, now): a probe that did not answer is pending and
/// never quiet, whatever the ignore patterns say; a closed page has nothing pending.
fn probe_state(outcome: &ProbeOutcome, globset: &GlobSetMatcher) -> (Vec<String>, f64, f64) {
    match outcome {
        ProbeOutcome::PageGone => (Vec::new(), 0.0, 1000.0),
        ProbeOutcome::Unanswered => (vec![PROBE_UNAVAILABLE.to_string()], 0.0, 0.0),
        ProbeOutcome::Answer(res) => {
            let pending = res["pending"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .filter(|desc| {
                            let url_part = desc.split_once(' ').map(|x| x.1).unwrap_or(desc);
                            !globset.is_match(url_part)
                        })
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let timing = extract_probe_timing(res);
            (
                pending,
                timing["last"].as_f64().unwrap_or(0.0),
                timing["now"].as_f64().unwrap_or(1000.0),
            )
        }
    }
}

fn probe_finite_animations(outcome: &ProbeOutcome) -> usize {
    match outcome {
        ProbeOutcome::Answer(res) => extract_probe_timing(res)["anims"]
            .as_u64()
            .unwrap_or(0) as usize,
        _ => 0,
    }
}

/// Decides the actionability result to keep after an eval timeout. Mirrors Chromium's
/// separation between element resolution and the async stability check: only report
/// `NotStable` when the timed-out probe actually resolved the element on the page.
fn actionability_after_timeout(
    previous: ActionPointResult,
    target_resolved_in_probe: bool,
) -> ActionPointResult {
    if target_resolved_in_probe {
        ActionPointResult::NotStable
    } else {
        previous
    }
}

/// A same-path re-selection fires the panel without a `change` event. It is done only when
/// the element's previous upload had the exact same canonical paths, the current `FileList`
/// matches the expected `(name, size)` entries, and the file state was sampled at least
/// 80 ms after the panel was seen to fire for this upload generation.
fn reselect_done(
    triggered_at: Option<tokio::time::Instant>,
    sampled_at: tokio::time::Instant,
    applied: u64,
    expected: u64,
    same_path_reselect: bool,
    files_match: bool,
) -> bool {
    same_path_reselect
        && files_match
        && applied == expected
        && triggered_at.is_some_and(|t| sampled_at >= t + Duration::from_millis(80))
}

#[cfg(test)]
mod shim_tests {
    use super::fill_emulation_shim;

    #[test]
    fn placeholders_are_filled_in_a_single_pass() {
        let out = fill_emulation_shim("a=__PR_LOCALE__;b=__PR_TZ__;", Some("x__PR_TZ__y"), Some("Europe/Paris"));
        assert_eq!(out, "a=\"x__PR_TZ__y\";b=\"Europe/Paris\";");
        let none = fill_emulation_shim("a=__PR_LOCALE__;b=__PR_TZ__;", None, None);
        assert_eq!(none, "a=null;b=null;");
    }

    #[test]
    fn media_emulation_shim_discovers_preexisting_and_reconnected_shadow_roots() {
        let shim = include_str!("media_emulation_shim.js")
            .replace("__PR_REDUCED_MOTION__", "\"reduce\"")
            .replace("__PR_FORCED_COLORS__", "null")
            .replace("__PR_CONTRAST__", "null");

        let harness = format!(
            r#"
const observers = [];
class FakeMutationObserver {{
  constructor(cb) {{ this.cb = cb; observers.push(this); }}
  observe() {{}}
}}
const makeRule = (mediaText) => ({{ media: {{ mediaText }} }});
const makeShadow = (host, mediaText) => {{
  const rule = makeRule(mediaText);
  return {{
    host,
    rule,
    styleSheets: [{{ cssRules: [rule] }}],
    adoptedStyleSheets: [],
    children: [],
  }};
}};
const makeEl = (tag, children = []) => ({{
  nodeType: 1,
  tagName: tag.toUpperCase(),
  children,
  isConnected: true,
  shadowRoot: null,
  get firstElementChild() {{ return this.children.find(c => c.nodeType === 1) || null; }},
  querySelector() {{ return null; }},
}});

// 1. Pre-existing open shadow root present BEFORE shim runs.
const preHost = makeEl('x-preexisting');
preHost.shadowRoot = makeShadow(preHost, '(prefers-reduced-motion: reduce)');
const docEl = makeEl('html', [preHost]);

// 2. Web component that will attach, detach (pruned), and reconnect later.
const reHost = makeEl('x-reconnect');
reHost.shadowRoot = makeShadow(reHost, '(prefers-reduced-motion: reduce)');
const reWrapper = makeEl('div', [reHost]);

let qsaStarCalls = 0;
globalThis.MutationObserver = FakeMutationObserver;
globalThis.Element = function Element() {{}};
globalThis.Element.prototype = {{ attachShadow() {{ return null; }} }};
globalThis.document = {{
  readyState: 'complete',
  documentElement: docEl,
  styleSheets: [],
  adoptedStyleSheets: [],
  children: [docEl],
  querySelectorAll(sel) {{
    if (sel === '*') qsaStarCalls++;
    return [];
  }},
  createTreeWalker(root) {{
    const flat = [];
    const walk = (n) => {{
      for (const c of (n.children || [])) {{
        if (c.nodeType === 1) flat.push(c);
        walk(c);
      }}
    }};
    walk(root);
    let idx = 0;
    return {{ nextNode() {{ return idx < flat.length ? flat[idx++] : null; }} }};
  }},
}};

{shim}

if (qsaStarCalls !== 0) {{
  console.error('Unexpected querySelectorAll("*") calls:', qsaStarCalls);
  process.exit(1);
}}
if (preHost.shadowRoot.rule.media.mediaText !== '(min-width: 0px)') {{
  console.error('Pre-existing shadow root not rewritten:', preHost.shadowRoot.rule.media.mediaText);
  process.exit(1);
}}

// Connect reWrapper (containing nested reHost) via MutationObserver along with a style record first.
const obs = observers[0];
const styleEl = makeEl('style');
obs.cb([
  {{ type: 'childList', addedNodes: [styleEl] }},
  {{ type: 'childList', addedNodes: [reWrapper] }},
]);
if (reHost.shadowRoot.rule.media.mediaText !== '(min-width: 0px)') {{
  console.error('Nested added shadow root not rewritten after style record:', reHost.shadowRoot.rule.media.mediaText);
  process.exit(1);
}}

// Detach reHost and trigger a sync so it gets pruned from trackedShadows AND seenShadows.
reHost.isConnected = false;
const reg = globalThis[Symbol.for('playright.mediaEmulation')];
reg.set('no-preference', null, null);
// While detached it was pruned (not updated).
if (reHost.shadowRoot.rule.media.mediaText !== '(min-width: 0px)') {{
  console.error('Detached shadow root should have been pruned');
  process.exit(1);
}}

// Re-connect reHost via MutationObserver and verify it is re-tracked & updated to match current state!
reHost.isConnected = true;
obs.cb([{{ type: 'childList', addedNodes: [reWrapper] }}]);
if (reHost.shadowRoot.rule.media.mediaText !== '(max-width: 0px)') {{
  console.error('Reconnected shadow root not re-tracked/rewritten:', reHost.shadowRoot.rule.media.mediaText);
  process.exit(1);
}}

// Toggle back to reduce and confirm reconnected shadow root stays tracked.
reg.set('reduce', null, null);
if (reHost.shadowRoot.rule.media.mediaText !== '(min-width: 0px)') {{
  console.error('Reconnected shadow root did not update on subsequent set():', reHost.shadowRoot.rule.media.mediaText);
  process.exit(1);
}}
console.log('ok');
"#
        );

        let output = std::process::Command::new("node")
            .arg("-e")
            .arg(&harness)
            .output()
            .expect("node must be available to test media_emulation_shim.js");
        assert!(
            output.status.success(),
            "media_emulation_shim node harness failed: stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "ok");
    }
}

#[cfg(test)]
mod settle_probe_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn timeout() -> EngineError {
        EngineError::coded(ErrorCode::NavigationTimeout, "playright-webkit RPC 'settle_probe' timed out", true)
    }
    fn gone() -> EngineError {
        EngineError::coded(ErrorCode::ScriptEvaluationError, "page not found", false)
    }

    #[tokio::test]
    async fn timeouts_are_retried_then_unanswered() {
        let calls = AtomicUsize::new(0);
        let out = probe_with_retry(Duration::from_millis(60), |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Err(timeout())
            }
        })
        .await
        .unwrap();
        assert!(calls.load(Ordering::SeqCst) > 1, "retried");
        assert!(matches!(out, ProbeOutcome::Unanswered));
    }

    #[tokio::test]
    async fn a_retry_is_capped_by_the_budget() {
        let started = tokio::time::Instant::now();
        let out = probe_with_retry(Duration::from_millis(100), |limit| async move {
            tokio::time::sleep(limit).await;
            Err(timeout())
        })
        .await
        .unwrap();
        assert!(matches!(out, ProbeOutcome::Unanswered));
        assert!(started.elapsed() < Duration::from_millis(400));
    }

    #[tokio::test]
    async fn a_closed_page_is_done_at_once_not_pending() {
        for err in [gone as fn() -> EngineError, || EngineError::Disconnected("helper gone".into())] {
            let calls = AtomicUsize::new(0);
            let out = probe_with_retry(PROBE_BUDGET, |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                async move { Err(err()) }
            })
            .await
            .unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), 1, "no retry on a closed page");
            let (pending, last, now) = probe_state(&out, &GlobSetMatcher::empty());
            assert!(pending.is_empty());
            assert!(now - last >= 1000.0, "quiet");
        }
    }

    #[tokio::test]
    async fn other_errors_propagate() {
        let r = probe_with_retry(PROBE_BUDGET, |_| async {
            Err(EngineError::coded(ErrorCode::ScriptEvaluationError, "boom", false))
        })
        .await;
        assert!(r.is_err());
    }

    #[test]
    fn an_unanswered_probe_is_pending_and_never_quiet_even_with_ignore_globs() {
        let all = GlobSetMatcher::from_patterns(&["**"]).unwrap();
        let (pending, last, now) = probe_state(&ProbeOutcome::Unanswered, &all);
        assert_eq!(pending, vec![PROBE_UNAVAILABLE.to_string()]);
        assert!(now - last < 1.0);
    }

    #[test]
    fn decode_webkit_eval_value_supports_direct_value_and_legacy_value_json() {
        assert_eq!(
            decode_webkit_eval_value(json!({ "value": { "ok": true, "n": 42 } })),
            json!({ "ok": true, "n": 42 })
        );
        assert_eq!(decode_webkit_eval_value(json!({ "value": null })), Value::Null);
        assert_eq!(
            decode_webkit_eval_value(json!({ "value_json": "{\"legacy\":1}" })),
            json!({ "legacy": 1 })
        );
        assert_eq!(decode_webkit_eval_value(json!({})), Value::Null);

        let direct = ProbeOutcome::Answer(json!({
            "pending": [],
            "timing": { "last": 12.5, "now": 150.0, "anims": 2 }
        }));
        let (pending, last, now) = probe_state(&direct, &GlobSetMatcher::empty());
        assert!(pending.is_empty());
        assert_eq!((last, now), (12.5, 150.0));
        assert_eq!(probe_finite_animations(&direct), 2);
    }

    #[tokio::test]
    async fn the_page_script_failure_flag_means_unanswered() {
        let out = probe_with_retry(PROBE_BUDGET, |_| async { Ok(json!({ "pending": [], "probe_failed": true })) })
            .await
            .unwrap();
        assert!(matches!(out, ProbeOutcome::Unanswered));
    }

    #[test]
    fn a_reselect_needs_a_file_sample_taken_after_the_panel_fired() {
        let t0 = tokio::time::Instant::now();
        let ms = Duration::from_millis;
        // Panel not seen yet: never done, whatever the count says.
        assert!(!reselect_done(None, t0 + ms(500), 1, 1, true, true));
        // Sampled right as the panel was seen: the list may not be applied yet.
        assert!(!reselect_done(Some(t0), t0 + ms(10), 1, 1, true, true));
        assert!(!reselect_done(Some(t0 + ms(100)), t0, 1, 1, true, true));
        assert!(!reselect_done(Some(t0), t0 + ms(100), 2, 1, true, true));
        // Replacing a file (different path or non-matching FileList) must never take the
        // same-path shortcut, no matter how long ago the panel fired.
        assert!(!reselect_done(Some(t0), t0 + ms(500), 1, 1, false, true));
        assert!(!reselect_done(Some(t0), t0 + ms(500), 1, 1, false, false));
        assert!(!reselect_done(Some(t0), t0 + ms(500), 1, 1, true, false));
        assert!(reselect_done(Some(t0), t0 + ms(100), 1, 1, true, true));
    }

    #[test]
    fn actionability_timeout_never_clobbers_not_found_without_resolved_target() {
        assert!(matches!(
            actionability_after_timeout(ActionPointResult::NotFound, false),
            ActionPointResult::NotFound
        ));
        assert!(matches!(
            actionability_after_timeout(ActionPointResult::NotVisible, false),
            ActionPointResult::NotVisible
        ));
        assert!(matches!(
            actionability_after_timeout(ActionPointResult::NotFound, true),
            ActionPointResult::NotStable
        ));
        assert!(matches!(
            actionability_after_timeout(ActionPointResult::NotVisible, true),
            ActionPointResult::NotStable
        ));
    }

    #[test]
    fn resolve_target_el_js_iterates_all_matching_shadow_hosts() {
        assert!(
            WEBKIT_RESOLVE_TARGET_EL_JS.contains("const deepQueryAllBranch = (branchSel, root) =>"),
            "WEBKIT_RESOLVE_TARGET_EL_JS must define deepQueryAllBranch"
        );
        assert!(
            WEBKIT_RESOLVE_TARGET_EL_JS.contains("for (const hostHit of deepQueryAllBranch(hostPart, root))"),
            "deepQueryBranch must iterate all matching shadow hosts"
        );
    }

    #[test]
    fn media_emulation_state_merges_and_clears_dimensions() {
        let mut st = MediaEmulationState::default();
        assert!(!st.has_css_feature_overrides());
        st.apply(Some("print"), None, Some("reduce"), None, Some("more"));
        assert_eq!(st.media.as_deref(), Some("print"));
        assert_eq!(st.reduced_motion.as_deref(), Some("reduce"));
        assert_eq!(st.forced_colors, None);
        assert_eq!(st.contrast.as_deref(), Some("more"));
        assert!(st.has_css_feature_overrides());

        // Absent options keep previous values; `"null"` clears only the named dimension.
        st.apply(None, None, Some("null"), Some("active"), Some("null"));
        assert_eq!(st.media.as_deref(), Some("print"));
        assert_eq!(st.reduced_motion, None);
        assert_eq!(st.forced_colors.as_deref(), Some("active"));
        assert_eq!(st.contrast, None);
        assert!(st.has_css_feature_overrides());

        st.apply(Some("null"), None, None, Some("null"), None);
        assert_eq!(st, MediaEmulationState::default());
        assert!(!st.has_css_feature_overrides());
    }

    #[test]
    fn fill_media_emulation_shim_substitutes_all_placeholders() {
        let out = fill_media_emulation_shim(
            MEDIA_EMULATION_SHIM_JS,
            Some("reduce"),
            Some("active"),
            None,
        );
        assert!(!out.contains("__PR_REDUCED_MOTION__"));
        assert!(!out.contains("__PR_FORCED_COLORS__"));
        assert!(!out.contains("__PR_CONTRAST__"));
        assert!(out.contains("const cfgReducedMotion = \"reduce\";"));
        assert!(out.contains("const cfgForcedColors = \"active\";"));
        assert!(out.contains("const cfgContrast = null;"));
    }

    #[test]
    fn fill_emulation_shim_substitutes_placeholders_and_wraps_workers() {
        let out = fill_emulation_shim(EMULATION_SHIM_JS, Some("fr-FR"), Some("Europe/Paris"));
        assert!(!out.contains("__PR_LOCALE__"));
        assert!(!out.contains("__PR_TZ__"));
        assert!(out.contains("})(\"fr-FR\", \"Europe/Paris\");"));
        assert!(out.contains("const WorkerProxy = new Proxy(NativeWorker"));
    }

    #[tokio::test]
    async fn poll_sink_queue_enables_notify_before_unlock_and_drains_bursts() {
        let sink = Arc::new(Mutex::new(PageRouteSink::new()));
        {
            let mut guard = sink.lock().await;
            guard.dialog_queue.push_back(InterceptedDialogPayload {
                dialog_id: "d1".into(),
                dialog_type: "alert".into(),
                message: "first".into(),
                default_value: None,
            });
            guard.dialog_queue.push_back(InterceptedDialogPayload {
                dialog_id: "d2".into(),
                dialog_type: "alert".into(),
                message: "second".into(),
                default_value: None,
            });
            guard.dialog_notify.notify_one();
        }

        let first = poll_sink_queue(
            &sink,
            100,
            |s| &s.dialog_notify,
            |s| &mut s.dialog_queue,
        )
        .await
        .unwrap();
        assert_eq!(first.as_ref().map(|d| d.dialog_id.as_str()), Some("d1"));

        let second = poll_sink_queue(
            &sink,
            100,
            |s| &s.dialog_notify,
            |s| &mut s.dialog_queue,
        )
        .await
        .unwrap();
        assert_eq!(second.as_ref().map(|d| d.dialog_id.as_str()), Some("d2"));

        // Wakeup race check: concurrent producer pushing right as waiter parks wakes within <50ms.
        let sink_prod = Arc::clone(&sink);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let mut guard = sink_prod.lock().await;
            guard.dialog_queue.push_back(InterceptedDialogPayload {
                dialog_id: "d3".into(),
                dialog_type: "confirm".into(),
                message: "third".into(),
                default_value: None,
            });
            guard.dialog_notify.notify_one();
        });
        let started = tokio::time::Instant::now();
        let third = poll_sink_queue(
            &sink,
            2_000,
            |s| &s.dialog_notify,
            |s| &mut s.dialog_queue,
        )
        .await
        .unwrap();
        assert_eq!(third.as_ref().map(|d| d.dialog_id.as_str()), Some("d3"));
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn parse_webkit_version_plist_prefers_dotted_version() {
        let macos_26 = r#"<plist><dict>
            <key>CFBundleShortVersionString</key><string>22626</string>
            <key>CFBundleVersion</key><string>22626.1.17.11.7</string>
        </dict></plist>"#;
        assert_eq!(
            parse_webkit_version_plist(macos_26).as_deref(),
            Some("22626.1.17.11.7")
        );

        let dotted_short = r#"<plist><dict>
            <key>CFBundleShortVersionString</key><string>18.4</string>
            <key>CFBundleVersion</key><string>20621.1.15</string>
        </dict></plist>"#;
        assert_eq!(
            parse_webkit_version_plist(dotted_short).as_deref(),
            Some("18.4")
        );

        let undotted_only = r#"<plist><dict>
            <key>CFBundleShortVersionString</key><string>22626</string>
        </dict></plist>"#;
        assert_eq!(
            parse_webkit_version_plist(undotted_only).as_deref(),
            Some("22626.0")
        );
    }

    #[test]
    fn can_use_prewarmed_bypasses_emulated_context_options_and_validates_ua() {
        let base = ContextOptions {
            viewport: ViewportConfig::default(),
            extra_headers: BTreeMap::new(),
            ignore_https_errors: false,
            is_mobile: false,
            has_touch: false,
            user_agent: None,
            http_credentials: None,
            javascript_enabled: true,
            accept_downloads: true,
            offline: false,
            proxy: None,
            bypass_csp: false,
            service_workers: ServiceWorkersPolicy::Allow,
            use_default_context: false,
            no_viewport: false,
        };
        assert!(WebKitEngine::can_use_prewarmed(&base));

        let mut with_ua = base.clone();
        with_ua.user_agent = Some("kit".to_string());
        assert!(!WebKitEngine::can_use_prewarmed(&with_ua));

        let mut with_touch = base.clone();
        with_touch.has_touch = true;
        assert!(!WebKitEngine::can_use_prewarmed(&with_touch));

        let mut with_mobile = base.clone();
        with_mobile.is_mobile = true;
        assert!(!WebKitEngine::can_use_prewarmed(&with_mobile));

        let mut with_offline = base.clone();
        with_offline.offline = true;
        assert!(!WebKitEngine::can_use_prewarmed(&with_offline));

        let mut with_bypass_csp = base.clone();
        with_bypass_csp.bypass_csp = true;
        assert!(!WebKitEngine::can_use_prewarmed(&with_bypass_csp));

        let mut with_block_sw = base.clone();
        with_block_sw.service_workers = ServiceWorkersPolicy::Block;
        assert!(!WebKitEngine::can_use_prewarmed(&with_block_sw));

        assert!(validate_user_agent("PlayRightBot/2.0").is_ok());
        assert!(validate_user_agent("bad\r\nX-Inject: 1").is_err());
        assert!(validate_user_agent("bad\0nul").is_err());
    }
}

/// Race-free `Notify` queue poller: registers and enables the `Notified` waiter *before*
/// checking `queue.pop_front()` under the mutex, and re-notifies when burst items remain.
async fn poll_sink_queue<S, T>(
    sink: &Mutex<S>,
    timeout_ms: u64,
    get_notify: impl Fn(&S) -> &Arc<tokio::sync::Notify>,
    get_queue: impl Fn(&mut S) -> &mut VecDeque<T>,
) -> Result<Option<T>, EngineError> {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let notify = {
            let guard = sink.lock().await;
            Arc::clone(get_notify(&guard))
        };
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let mut guard = sink.lock().await;
            let queue = get_queue(&mut guard);
            if let Some(item) = queue.pop_front() {
                if !queue.is_empty() {
                    get_notify(&guard).notify_one();
                }
                return Ok(Some(item));
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(None);
        }
        if tokio::time::timeout_at(deadline, notified).await.is_err() {
            let mut guard = sink.lock().await;
            let queue = get_queue(&mut guard);
            let item = queue.pop_front();
            if !queue.is_empty() {
                get_notify(&guard).notify_one();
            }
            return Ok(item);
        }
    }
}
