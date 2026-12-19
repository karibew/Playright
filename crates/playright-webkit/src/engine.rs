use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use globset::{Glob, GlobSet, GlobSetBuilder};
use playright_engine::dom_js::{
    build_extract_interactive_with_node_ids_js, build_resolve_selector_js,
    rebound_role_for_lost_node, CAPTURE_PAGE_STATE_JS, CHECK_ACTIONABILITY_FN_JS,
    EXTRACT_OVERLAY_JS, SELECT_OPTIONS_FN_JS,
};
use playright_engine::locator_js::{
    build_assert_locator_js, build_assert_page_once_js, build_bounding_boxes_js,
    build_query_chain_all_js, build_query_chain_first_js, build_query_locator_js,
    build_query_selector_js, build_query_selector_on_this_fn, build_resolve_strict_locator_js,
    build_resolve_strict_locator_sync_js, extract_resilient_selector_fn_js,
    LOCATOR_RUNTIME_INSTALL_JS, LOCATOR_RUNTIME_SENTINEL,
};
use playright_engine::process_mem::{snapshot_webkit_xpc_pids, webkit_footprint_bytes_async};
use playright_engine::{
    ActionPointResult, AssertionOutcome, BrowserEngine, CaptureOptions, CapturedFrame,
    ContextOptions, CookieRecord, ElementBoundingBox, EngineCapabilities, EngineContext,
    EngineError, EngineHealth, EnginePage, EngineRawEvent, FormFieldDraft, InteractiveElementRaw,
    HitGuard, HitTarget, LifecycleState, LocatorMode, NavigationOutcome, NavigationSignal, NavigationSignals, OriginStorageSnapshot, ScrollSnapshot,
    SettleStateSnapshot,
};
use playright_protocol::{
    EngineKind, ErrorCode, ExposedBindingCallPayload, FrameInfo, HandleArg, HandlePropertyEntry,
    InterceptedDialogPayload, InterceptedRequestPayload, LocatorAssertionKind, LocatorChain,
    LocatorQueryKind, MouseButton, PageAssertionKind, RemoteHandleDescriptor, RouteResolution,
    SelectOptionSpec, TelemetryEventKind, ViewportConfig,
};
use serde_json::{json, Value};
use tokio::sync::{broadcast, Mutex};

use crate::proxy::ContextProxy;
use crate::resolve_webkit_helper_binary;
use crate::shm::ShmRingReader;
use crate::transport::{PageEventDispatch, PageRouteSink, WebKitTransport};

pub struct WebKitEngine {
    transport: Arc<WebKitTransport>,
    shm_reader: Arc<ShmRingReader>,
    baseline_xpc_pids: HashSet<u32>,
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
        }))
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

    async fn health_check(&self) -> Result<EngineHealth, EngineError> {
        let alive = self.transport.is_alive();
        let pid = Some(self.transport.pid());
        let tree_rss_bytes = if alive {
            webkit_footprint_bytes_async(self.transport.pid(), self.baseline_xpc_pids.clone()).await
        } else {
            0
        };
        Ok(EngineHealth {
            alive,
            pid,
            tree_rss_bytes,
            prewarmed_count: 0,
        })
    }

    async fn claim_context(
        &self,
        opts: ContextOptions,
    ) -> Result<Box<dyn EngineContext>, EngineError> {
        let mut unsupported: Vec<&'static str> = Vec::new();
        if opts.user_agent.is_some() {
            unsupported.push("userAgent");
        }
        if opts.is_mobile {
            unsupported.push("isMobile");
        }
        if opts.has_touch {
            unsupported.push("hasTouch");
        }
        if !unsupported.is_empty() {
            return Err(EngineError::coded(
                ErrorCode::UnsupportedByEngine,
                format!(
                    "use.{{{}}} is not supported by the WebKit engine; run this test on Chromium",
                    unsupported.join(", ")
                ),
                false,
            ));
        }

        let proxy = ContextProxy::start(
            opts.extra_headers.clone(),
            opts.http_credentials.clone(),
        )
        .await?;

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

        Ok(Box::new(WebKitContext {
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
        }))
    }

    async fn shutdown(&self) -> Result<(), EngineError> {
        self.transport.shutdown().await;
        Ok(())
    }
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
struct MediaEmulationState {
    media: Option<String>,
    reduced_motion: Option<String>,
    forced_colors: Option<String>,
    contrast: Option<String>,
}

impl MediaEmulationState {
    fn apply(
        &mut self,
        media: Option<&str>,
        reduced_motion: Option<&str>,
        forced_colors: Option<&str>,
        contrast: Option<&str>,
    ) {
        let slots = [
            (&mut self.media, media),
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

    fn has_css_feature_overrides(&self) -> bool {
        self.reduced_motion.is_some() || self.forced_colors.is_some() || self.contrast.is_some()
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
        if self.is_root {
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
            answer = stop => HitTarget::from_stop(answer.map(|res| {
                serde_json::from_str(res["value_json"].as_str().unwrap_or("null")).unwrap_or(Value::Null)
            })),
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
        let raw_json = res["value_json"].as_str().unwrap_or("null");
        let parsed: Value = serde_json::from_str(raw_json).unwrap_or(Value::Null);
        Ok(parsed)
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
            self.eval_in_world_raw("playright", LOCATOR_RUNTIME_INSTALL_JS, false, 5_000)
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

#[async_trait]
impl EnginePage for WebKitPage {
    fn page_id(&self) -> &str {
        &self.page_id
    }

    async fn navigate(&self, url: &str, timeout_ms: u64) -> Result<NavigationOutcome, EngineError> {
        self.clear_tracked_handles().await;
        let rpc_timeout = Duration::from_millis(timeout_ms)
            .saturating_add(Duration::from_secs(5))
            .max(Duration::from_secs(30));
        let res = self
            .transport
            .call_with_timeout(
                "navigate",
                json!({
                    "page_id": self.page_id,
                    "url": url,
                    "timeout_ms": timeout_ms,
                }),
                rpc_timeout,
            )
            .await
            .map_err(|e| {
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
        if !self.javascript_enabled {
            let script = playright_engine::dom_js::build_set_content_js(html, "commit", 0);
            let effective_timeout = if timeout_ms == 0 { 300_000 } else { timeout_ms };
            let eval_timeout = effective_timeout.saturating_add(500);
            let deadline = tokio::time::Instant::now() + Duration::from_millis(effective_timeout);
            self.eval_in_world_with_timeout("page", &script, true, eval_timeout)
                .await?;
            if wait_until != "commit" {
                loop {
                    if let Ok(rs) = self
                        .eval_in_world("playright", "document.readyState", false)
                        .await
                    {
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
        let eval_timeout = effective_timeout.saturating_add(500);
        let outer_timeout = Duration::from_millis(eval_timeout);
        let res = tokio::time::timeout(
            outer_timeout,
            self.eval_in_world_with_timeout("page", &script, true, eval_timeout),
        )
        .await;
        match res {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(err)) => {
                let msg = err.to_string();
                if msg.contains(playright_engine::dom_js::SET_CONTENT_TIMEOUT_MARKER)
                    || msg.contains("JavaScript evaluation timed out")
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

    async fn go_back(&self, timeout_ms: u64) -> Result<(), EngineError> {
        self.clear_tracked_handles().await;
        let rpc_timeout = Duration::from_millis(timeout_ms)
            .saturating_add(Duration::from_secs(5))
            .max(Duration::from_secs(30));
        self.transport
            .call_with_timeout(
                "go_back",
                json!({ "page_id": self.page_id, "timeout_ms": timeout_ms }),
                rpc_timeout,
            )
            .await?;
        Ok(())
    }

    async fn go_forward(&self, timeout_ms: u64) -> Result<(), EngineError> {
        self.clear_tracked_handles().await;
        let rpc_timeout = Duration::from_millis(timeout_ms)
            .saturating_add(Duration::from_secs(5))
            .max(Duration::from_secs(30));
        self.transport
            .call_with_timeout(
                "go_forward",
                json!({ "page_id": self.page_id, "timeout_ms": timeout_ms }),
                rpc_timeout,
            )
            .await?;
        Ok(())
    }

    async fn reload(&self, timeout_ms: u64) -> Result<(), EngineError> {
        self.clear_tracked_handles().await;
        let rpc_timeout = Duration::from_millis(timeout_ms)
            .saturating_add(Duration::from_secs(5))
            .max(Duration::from_secs(30));
        self.transport
            .call_with_timeout(
                "reload",
                json!({ "page_id": self.page_id, "timeout_ms": timeout_ms }),
                rpc_timeout,
            )
            .await?;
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
        let v: Value = serde_json::from_str(res["value_json"].as_str().unwrap_or("null")).unwrap_or(Value::Null);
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
        let js = build_extract_interactive_with_node_ids_js(full_page, max_badges);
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
        let combined_js = if let Some(bnid) = backend_node_id {
            let fallback_js = match rebound_role_for_lost_node(role_name, fallback_css, text_query) {
                Some(rebound_role) => {
                    let role_pair = rebound_role.as_ref().map(|(r, n)| (r.as_str(), n.as_str()));
                    build_resolve_selector_js(fallback_css, role_pair, text_query)
                }
                None => "(window.__prAmbiguousTarget = 0, null)".to_string(),
            };
            format!(
                r#"(async () => {{
  const __prById = (id) => {{
    const m = window.__pr_node_map;
    if (!m) return null;
    const entry = m.get(id);
    const node = entry && typeof entry.deref === 'function' ? entry.deref() : entry;
    return (node && node.isConnected) ? node : null;
  }};
  const el = __prById({bnid}) || ({fallback_js});
  if (!el) {{
    const n = window.__prAmbiguousTarget | 0;
    return n > 0 ? {{ status: 'ambiguous', count: n }} : {{ status: 'not_found' }};
  }}
  window.__pr_loc_target = el;
  return await ({CHECK_ACTIONABILITY_FN_JS}).call(el, {force}, __PR_LENIENT__, {skip_frame_wait});
}})()"#,
                skip_frame_wait = !self.javascript_enabled,
            )
        } else {
            let resolve_js = build_resolve_selector_js(fallback_css, role_name, text_query);
            format!(
                r#"(async () => {{
  const el = ({resolve_js});
  if (!el) {{
    const n = window.__prAmbiguousTarget | 0;
    return n > 0 ? {{ status: 'ambiguous', count: n }} : {{ status: 'not_found' }};
  }}
  window.__pr_loc_target = el;
  return await ({CHECK_ACTIONABILITY_FN_JS}).call(el, {force}, __PR_LENIENT__, {skip_frame_wait});
}})()"#,
                skip_frame_wait = !self.javascript_enabled,
            )
        };
        let strict_js = combined_js.replace("__PR_LENIENT__", "false");
        let lenient_js = combined_js.replace("__PR_LENIENT__", "true");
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
            let js = if lenient { &lenient_js } else { &strict_js };
            let probe = self
                .eval_in_world_with_timeout("playright", js, true, remaining_ms.clamp(250, 5000))
                .await;
            // A probe that never answered means the element is there but its page-side check
            // hung (frozen frames): report "not stable", as Chromium does, not "not found".
            if let Err(err) = &probe {
                if err.to_string().contains("timed out") {
                    last = ActionPointResult::NotStable;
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
    /// `mouseWheel`), so a page script dispatches the event and makes the scroll it would cause.
    async fn mouse_wheel(&self, delta_x: f64, delta_y: f64) -> Result<(), EngineError> {
        let pos = self
            .transport
            .call("mouse_position", json!({ "page_id": self.page_id }))
            .await?;
        let modifiers = self.held_modifiers().await;
        let args = json!([pos["x"], pos["y"], delta_x, delta_y, modifiers]);
        let js = format!("({WHEEL_SHIM_JS})(...{args})");
        self.eval_in_world("playright", &js, false).await?;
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

    async fn fill_target(
        &self,
        x: f64,
        y: f64,
        _backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
        value: &str,
        clear: bool,
    ) -> Result<(), EngineError> {
        self.mouse_click(x, y, MouseButton::Left, 1).await?;

        let css_json = serde_json::to_string(&fallback_css).unwrap_or("null".into());
        if clear {
            let prep_js = format!(
                r#"(() => {{
  const css = {css_json};
  {WEBKIT_RESOLVE_TARGET_EL_JS}
  const target = el || deepActive();
  if (!target) return false;
  window.__pr_loc_target = target;
  target.focus();
  if (typeof target.select === 'function') target.select();
  else if (target.isContentEditable) {{
    const doc = target.ownerDocument || document;
    const win = doc.defaultView || window;
    const r = doc.createRange();
    r.selectNodeContents(target);
    const s = win.getSelection();
    if (s) {{
      s.removeAllRanges();
      s.addRange(r);
    }}
  }}
  return true;
}})()"#
            );
            let _ = self.eval_in_world("playright", &prep_js, false).await;
            if value.is_empty() {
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
        for attempt in 0..2 {
            self.mouse_click(x, y, MouseButton::Left, 1).await?;
            let mut still_there = true;
            for _ in 0..20 {
                let now = self.eval_in_world("playright", READ_KEPT, false).await?;
                if now.get("checked").and_then(|v| v.as_bool()) == Some(checked) {
                    return Ok(());
                }
                still_there = now.get("connected").and_then(|v| v.as_bool()).unwrap_or(false);
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            if attempt == 0 && !still_there {
                break;
            }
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
        let paths: Vec<String> = files
            .into_iter()
            .map(|p| {
                std::fs::canonicalize(&p)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .to_string()
            })
            .collect();

        let css_json = serde_json::to_string(&fallback_css).unwrap_or("null".into());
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
  window.__pr_wk_upload_el = el;
  const gen = (window.__pr_wk_upload_gen = (window.__pr_wk_upload_gen || 0) + 1);
  window.__pr_wk_upload_done = 0;
  el.addEventListener('change', () => {{ window.__pr_wk_upload_done = gen; }}, {{ once: true }});
  return {{ left: left, x: left + width * 0.5, y: top + height * 0.5, w: width, h: height, gen: gen }};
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
  const el = window.__pr_wk_upload_el;
  if (!el) return;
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
        self.transport
            .call(
                "prepare_file_upload",
                json!({ "page_id": self.page_id, "files": paths }),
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
        let fallback_at = started_at + Duration::from_millis(250);
        let mut fallback_clicked = !(w >= 1.0 && h >= 1.0);
        let mut panel_triggered = false;
        let mut triggered_at: Option<tokio::time::Instant> = None;
        let probe_js = format!(
            "({{ len: window.__pr_wk_upload_el?.files?.length ?? 0, done: window.__pr_wk_upload_done === {gen} }})"
        );
        let applied_ok = loop {
            // Ask whether the panel fired BEFORE sampling the files, so the same-path shortcut
            // below only ever uses a file state read after the panel had run.
            if !panel_triggered {
                panel_triggered = self
                    .transport
                    .call("upload_panel_status", json!({ "page_id": self.page_id }))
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
            if change_done && applied == expected_len as u64 {
                break true;
            }
            // Re-selecting the exact same path on WebKit triggers `runOpenPanelWith` without a
            // second `change` event once the FileList is already populated.
            if reselect_done(triggered_at, sampled_at, applied, expected_len as u64) {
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
                .transport
                .call(
                    "prepare_file_upload",
                    json!({ "page_id": self.page_id, "files": Vec::<String>::new() }),
                )
                .await;
            return Err(EngineError::coded(
                ErrorCode::SettleTimeout,
                "WebKit file upload panel did not populate file input",
                true,
            ));
        }
        Ok(())
    }

    async fn capture_frame(&self, opts: CaptureOptions) -> Result<CapturedFrame, EngineError> {
        let slot_idx = self.shm_reader.next_slot_index();
        let mut slot_guard = self.shm_reader.lock_slot(slot_idx).await;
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
        let shm_name = info["shm_name"]
            .as_str()
            .ok_or_else(|| EngineError::Internal("missing shm_name from webkit helper".into()))?;
        let width = info["width"].as_u64().unwrap_or(1) as u32;
        let height = info["height"].as_u64().unwrap_or(1) as u32;
        let stride = info["stride"].as_u64().unwrap_or((width * 4) as u64) as usize;
        let css_width = info["css_width"].as_u64().unwrap_or(width as u64) as u32;
        let css_height = info["css_height"].as_u64().unwrap_or(height as u64) as u32;
        let byte_len = (height as usize) * stride;

        let pixels = ShmRingReader::read_locked_slot(&mut slot_guard, shm_name, byte_len)?;
        drop(slot_guard);
        Ok(CapturedFrame::Rgba8 {
            pixels,
            width,
            height,
            css_width,
            css_height,
        })
    }

    async fn capture_page_state(
        &self,
    ) -> Result<(Vec<OriginStorageSnapshot>, ScrollSnapshot, Vec<FormFieldDraft>, bool), EngineError>
    {
        // Same world as every other secret-field check, so fields remembered as credentials
        // there are skipped here too.
        let val = self.eval_in_world("playright", CAPTURE_PAGE_STATE_JS, false).await?;
        let origin = val["origin"].as_str().unwrap_or_default().to_string();
        let local_storage: BTreeMap<String, String> =
            serde_json::from_value(val["local_storage"].clone()).unwrap_or_default();
        let session_storage: BTreeMap<String, String> =
            serde_json::from_value(val["session_storage"].clone()).unwrap_or_default();

        let mut origins = Vec::new();
        if !origin.is_empty()
            && origin != "null"
            && (!local_storage.is_empty() || !session_storage.is_empty())
        {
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
        let val = self
            .eval_in_world("playright", EXTRACT_OVERLAY_JS, false)
            .await?;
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
        let _ = self.eval_in_world("playright", &js, true).await?;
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

        // The helper's answer is bounded and retried within `PROBE_BUDGET`: a loaded machine can
        // miss one deadline. Only a timeout counts as "did not answer"; a closed page is done.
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

        // The host's `settle_probe` RPC predates animation tracking; ask the page directly,
        // unless the page is already gone or unresponsive.
        let finite_animations_running = if matches!(outcome, ProbeOutcome::Answer(_)) {
            self.eval_in_world_with_timeout(
                "playright",
                playright_engine::dom_js::FINITE_ANIMATIONS_JS,
                false,
                300,
            )
            .await
            .ok()
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize
        } else {
            0
        };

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
            guard.apply(media, reduced_motion, forced_colors, contrast);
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
    ) -> Result<ActionPointResult, EngineError> {
        let val = if !self.javascript_enabled {
            let script = build_resolve_strict_locator_sync_js(chain, mode);
            let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
            let mut last_val = json!({ "status": "not_found" });
            loop {
                match self
                    .eval_in_world_with_timeout("playright", &script, true, 5_000)
                    .await
                {
                    Ok(v) => {
                        let st = v["status"].as_str().unwrap_or("not_found");
                        if st == "ready" || st == "strict_violation" || timeout_ms == 0 {
                            break v;
                        }
                        last_val = v;
                    }
                    Err(err) if Self::is_eval_interrupted_by_nav(&err) => {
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
                .eval_with_nav_retry("playright", timeout_ms, true, |rem| {
                    build_resolve_strict_locator_js(chain, mode, rem)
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
        let status = val["status"].as_str().unwrap_or("not_found");
        match status {
            "ready" => Ok(ActionPointResult::Ready {
                x: val["x"].as_f64().unwrap_or(0.0),
                y: val["y"].as_f64().unwrap_or(0.0),
                backend_node_id: None,
            }),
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
            let script = build_query_locator_js(chain, query, 0);
            let immediate_only = matches!(
                query,
                LocatorQueryKind::PageContent
                    | LocatorQueryKind::Count
                    | LocatorQueryKind::EvaluateAll { .. }
            );
            let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
            let mut last_val = json!({ "not_found": true });
            loop {
                match self
                    .eval_in_world_with_timeout(world, &script, true, 5_000)
                    .await
                {
                    Ok(v) => {
                        if immediate_only
                            || v["ok"].as_bool().unwrap_or(false)
                            || v["strict_violation"].as_bool().unwrap_or(false)
                            || timeout_ms == 0
                        {
                            break Ok(v);
                        }
                        last_val = v;
                    }
                    Err(err) if Self::is_eval_interrupted_by_nav(&err) => {
                        if tokio::time::Instant::now() >= deadline {
                            break Err(err);
                        }
                    }
                    Err(err) => break Err(err),
                }
                if tokio::time::Instant::now() >= deadline {
                    break Ok(last_val);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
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
            Err(err) if Self::is_eval_interrupted_by_nav(&err) => match query {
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
        };
        if matches!(
            query,
            LocatorQueryKind::PageContent | LocatorQueryKind::Count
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
                match self
                    .eval_in_world_with_timeout("playright", &script, true, 5_000)
                    .await
                {
                    Ok(v) => {
                        if v["passed"].as_bool().unwrap_or(false)
                            || v["fatal"].as_bool().unwrap_or(false)
                            || timeout_ms == 0
                        {
                            break v;
                        }
                        last_val = v;
                    }
                    Err(err) if Self::is_eval_interrupted_by_nav(&err) => {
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
            }
        };
        Ok(AssertionOutcome {
            passed: val["passed"].as_bool().unwrap_or(false),
            strict_violation: val["strict_violation"].as_bool().unwrap_or(false),
            message: val["message"]
                .as_str()
                .unwrap_or("assertion failed")
                .to_string(),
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
        let mut last_actual: Option<String> = None;
        let is_url_assert = matches!(assertion, PageAssertionKind::ToHaveUrl { .. });

        loop {
            match self
                .eval_in_world_with_timeout("playright", &script, false, 1_000)
                .await
            {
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
                    if let Some(ref act) = outcome.actual {
                        last_actual = Some(act.clone());
                    }

                    if negate {
                        let rs = val["rs"].as_str().unwrap_or("complete");
                        let url_now = val["url"].as_str().unwrap_or("");
                        let title_now = val["title"].as_str().unwrap_or("");
                        let has_body = val["hasBody"].as_bool().unwrap_or(true);
                        let has_title_el = val["hasTitleEl"].as_bool().unwrap_or(false);
                        let blank_loading = if url_now.is_empty() || url_now == "about:blank" {
                            match self.current_url_title_loading().await {
                                Ok((_, _, wk_loading)) => wk_loading || rs == "loading",
                                Err(err) if matches!(err, EngineError::Disconnected(_)) => {
                                    return Err(err);
                                }
                                Err(_) => rs == "loading",
                            }
                        } else {
                            false
                        };
                        let title_loading = !is_url_assert
                            && title_now.is_empty()
                            && rs == "loading"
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
                        return Ok(AssertionOutcome {
                            passed: false,
                            strict_violation: false,
                            message: format!("page assertion failed: {err}"),
                            expected: None,
                            actual: last_actual,
                        });
                    }
                }
            }

            if tokio::time::Instant::now() >= deadline {
                return Ok(last_outcome.unwrap_or_else(|| AssertionOutcome {
                    passed: false,
                    strict_violation: false,
                    message: "page assertion timed out".to_string(),
                    expected: None,
                    actual: last_actual,
                }));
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
        let val = self.eval_in_world("playright", &script, false).await?;
        let boxes: Vec<Option<ElementBoundingBox>> =
            serde_json::from_value(val).unwrap_or_else(|_| vec![None; chains.len()]);
        Ok(boxes)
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
        let extract_js = extract_resilient_selector_fn_js();
        let js = format!(
            r#"(() => {{
  const css = {css_json};
  {WEBKIT_RESOLVE_TARGET_EL_JS}
  if (!el) return null;
  return ({extract_js}).call(el, css);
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
        let raw = res["value_json"].as_str().unwrap_or("null");
        Ok(serde_json::from_str(raw).unwrap_or(Value::Null))
    }

    async fn navigate_frame(
        &self,
        frame_id: &str,
        url: &str,
        wait_until: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Result<String, EngineError> {
        let total_ms = timeout_ms.unwrap_or(30_000);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(total_ms);
        let mut events_rx = self.subscribe_events();
        self.transport
            .call_with_timeout(
                "navigate_frame",
                json!({
                    "page_id": self.page_id,
                    "frame_id": frame_id,
                    "url": url,
                    "timeout_ms": total_ms,
                }),
                Duration::from_millis(total_ms.saturating_add(2_000)),
            )
            .await?;

        let target_state = wait_until.unwrap_or("load");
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

/// (pending descriptions, last DOM mutation, now): a probe that did not answer is pending and
/// never quiet, whatever the ignore patterns say; a closed page has nothing pending.
fn probe_state(outcome: &ProbeOutcome, globset: &GlobSet) -> (Vec<String>, f64, f64) {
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
            let timing: Value = res["timing_json"]
                .as_str()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_else(|| json!({ "last": 0.0, "now": 1000.0 }));
            (
                pending,
                timing["last"].as_f64().unwrap_or(0.0),
                timing["now"].as_f64().unwrap_or(1000.0),
            )
        }
    }
}

/// A same-path re-selection fires the panel without a `change` event. It is done only when the
/// file state was sampled at least 80 ms after the panel was seen to fire, never before.
fn reselect_done(
    triggered_at: Option<tokio::time::Instant>,
    sampled_at: tokio::time::Instant,
    applied: u64,
    expected: u64,
) -> bool {
    applied == expected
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
            let (pending, last, now) = probe_state(&out, &GlobSet::empty());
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
        let all = GlobSetBuilder::new().add(Glob::new("**").unwrap()).build().unwrap();
        let (pending, last, now) = probe_state(&ProbeOutcome::Unanswered, &all);
        assert_eq!(pending, vec![PROBE_UNAVAILABLE.to_string()]);
        assert!(now - last < 1.0);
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
        assert!(!reselect_done(None, t0 + ms(500), 1, 1));
        // Sampled right as the panel was seen: the list may not be applied yet.
        assert!(!reselect_done(Some(t0), t0 + ms(10), 1, 1));
        assert!(!reselect_done(Some(t0 + ms(100)), t0, 1, 1));
        assert!(!reselect_done(Some(t0), t0 + ms(100), 2, 1));
        assert!(reselect_done(Some(t0), t0 + ms(100), 1, 1));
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
        st.apply(Some("print"), Some("reduce"), None, Some("more"));
        assert_eq!(st.media.as_deref(), Some("print"));
        assert_eq!(st.reduced_motion.as_deref(), Some("reduce"));
        assert_eq!(st.forced_colors, None);
        assert_eq!(st.contrast.as_deref(), Some("more"));
        assert!(st.has_css_feature_overrides());

        // Absent options keep previous values; `"null"` clears only the named dimension.
        st.apply(None, Some("null"), Some("active"), Some("null"));
        assert_eq!(st.media.as_deref(), Some("print"));
        assert_eq!(st.reduced_motion, None);
        assert_eq!(st.forced_colors.as_deref(), Some("active"));
        assert_eq!(st.contrast, None);
        assert!(st.has_css_feature_overrides());

        st.apply(Some("null"), None, Some("null"), None);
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
