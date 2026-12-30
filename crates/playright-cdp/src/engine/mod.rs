use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use playright_engine::{
    parse_png_dimensions, parse_webp_dimensions, shared as engine_shared, ActionPointResult,
    AssertionOutcome, BrowserEngine, CachedPatternMatcher, CaptureOptions, CapturedFrame,
    ContextOptions, CookieRecord, DiscoveredEngineContext, EngineCapabilities, EngineContext,
    EngineError, EngineHealth, EnginePage, EngineRawEvent, FormFieldDraft, GlobSetMatcher,
    HitGuard, HitTarget, InteractiveElementRaw, LifecycleState, LocatorMode,
    MediaEmulationState as MediaEmulation, NavigationOutcome, NavigationSignal, NavigationSignals,
    OriginStorageSnapshot, ScreencastFrame, SettleStateSnapshot,
    BLOCK_SERVICE_WORKERS_INIT_SCRIPT,
};
use playright_protocol::{
    ConsoleLocation, EngineKind, ErrorCode, ExposedBindingCallPayload,
    FileChooserPayloadFile, FrameInfo, GeolocationSpec, HandleArg, HandlePropertyEntry,
    HttpCredentialsSpec, InterceptedDialogPayload, InterceptedFileChooserPayload,
    InterceptedRequestPayload, LocatorAssertionKind, LocatorChain, LocatorQueryKind, LocatorStep,
    MouseButton, NetworkDetail, PageAssertionKind, ProxySpec, RemoteHandleDescriptor,
    RouteResolution, SelectOptionSpec, ServiceWorkersPolicy, TelemetryEventKind, ViewportConfig,
    WorkerTargetInfo,
};
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, oneshot, Mutex, Notify, RwLock};
use tracing::warn;

use crate::launcher::{process_tree_rss_bytes_async, ChromiumLaunchConfig, IgnoreDefaultArgs};
use crate::locator_js::{
    build_assert_locator_js, build_collect_evaluate_all_targets_stub_js, build_query_chain_all_js,
    build_query_chain_all_stub_js, build_query_chain_first_js, build_query_chain_first_stub_js,
    build_query_locator_js, build_query_selector_js, build_query_selector_on_this_fn,
    build_resolve_strict_locator_js, build_wait_for_evaluate_target_stub_js,
    extract_resilient_selector_fn_js, EXTRACT_RESILIENT_SELECTOR_STUB_FN_JS,
    LOCATOR_RUNTIME_SENTINEL,
};
use crate::scripts::{
    build_extract_interactive_stub_js, build_resolve_selector_stub_js, build_restore_drafts_js,
    build_storage_init_script, CHECK_ACTIONABILITY_FN_JS, CHECK_ACTIONABILITY_STUB_FN_JS,
    SELECT_OPTIONS_FN_JS,
};
use crate::transport::{CdpConnection, CdpEvent};


mod basic_auth_replay;
mod context;
mod handles;
mod page;
mod router;
mod state;
mod utils;
#[cfg(test)]
mod router_tests;

pub use context::ChromiumContext;
pub use page::ChromiumPage;

use handles::*;
use page::{is_cdp_call_timeout, prime_target_activity, MouseState};
use router::*;
use state::*;
use utils::*;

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
    collector: tokio::task::JoinHandle<Result<Vec<u8>, EngineError>>,
    cancel_tx: oneshot::Sender<()>,
}

pub struct ChromiumEngine {
    launch_cfg: ChromiumLaunchConfig,
    conn: Arc<CdpConnection>,
    browser_version: Option<String>,
    prewarmed: Arc<Mutex<VecDeque<PrewarmedSlot>>>,
    prewarmed_target: usize,
    persistent_mode: bool,
    external_cdp: bool,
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
        let pid = self.conn.pid();
        (self.conn.is_alive() && pid > 0).then_some(pid)
    }

    /// Cheap in-process liveness check that works for both spawned Chromium (`pid > 0`)
    /// and external CDP WebSocket connections (`pid == 0`, e.g. `connectOverCDP`).
    pub fn is_alive(&self) -> bool {
        self.conn.health_check()
    }

    /// Resolves once the underlying CDP transport disconnects (e.g. external Chromium exited).
    pub async fn wait_disconnected(&self) {
        self.conn.wait_disconnected().await;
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
        Self::launch_with_mode(launch_cfg, prewarmed_target, false).await
    }

    /// Launches Chromium bound to a caller-managed persistent `user_data_dir` with zero
    /// prewarmed incognito contexts and a 3-second graceful shutdown flush window.
    pub async fn launch_persistent(
        launch_cfg: ChromiumLaunchConfig,
    ) -> Result<Arc<Self>, EngineError> {
        Self::launch_with_mode(launch_cfg, 0, true).await
    }

    async fn launch_with_mode(
        launch_cfg: ChromiumLaunchConfig,
        prewarmed_target: usize,
        persistent_mode: bool,
    ) -> Result<Arc<Self>, EngineError> {
        let backoffs_ms = [50u64, 100, 200, 400];
        let mut last_err = None;
        for attempt in 0..=backoffs_ms.len() {
            if attempt > 0 {
                if !persistent_mode {
                    for lock_name in ["SingletonLock", "SingletonSocket", "SingletonCookie"] {
                        let _ = std::fs::remove_file(launch_cfg.user_data_dir.join(lock_name));
                    }
                }
                tokio::time::sleep(Duration::from_millis(backoffs_ms[attempt - 1])).await;
            }
            match Self::launch_once(launch_cfg.clone(), prewarmed_target, persistent_mode).await {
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
        persistent_mode: bool,
    ) -> Result<Arc<Self>, EngineError> {
        let conn = CdpConnection::spawn(&launch_cfg)?;
        let handshake_timeout = launch_cfg
            .launch_timeout_ms
            .map(|ms| Duration::from_millis(ms.max(1000)))
            .unwrap_or(Duration::from_secs(10));
        let version_res = match conn
            .call_with_timeout(None, "Browser.getVersion", None, handshake_timeout)
            .await
        {
            Ok(v) => v,
            Err(err) => {
                conn.shutdown().await;
                return Err(err);
            }
        };
        let browser_version = version_res["product"]
            .as_str()
            .and_then(|p| p.split('/').nth(1).or(Some(p)))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let page_dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
        let download_retry_notify = Arc::new(Notify::new());
        let shutting_down = Arc::new(AtomicBool::new(false));
        let browser_rx = conn.subscribe_browser_events();

        let effective_prewarm = if persistent_mode {
            0
        } else {
            prewarmed_target.max(1)
        };

        let engine = Arc::new(Self {
            launch_cfg,
            conn: conn.clone(),
            browser_version,
            prewarmed: Arc::new(Mutex::new(VecDeque::new())),
            prewarmed_target: effective_prewarm,
            persistent_mode,
            external_cdp: false,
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
        if effective_prewarm == 0 {
            return Ok(engine);
        }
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

    /// Connects to an existing external Chromium browser over CDP WebSocket (`ws://...`).
    /// Never prewarms incognito contexts and never sends `Browser.close` on shutdown.
    pub async fn connect_cdp(
        ws_url: &str,
        headers: &BTreeMap<String, String>,
        timeout: Duration,
    ) -> Result<Arc<Self>, EngineError> {
        let conn = CdpConnection::connect_ws(ws_url, headers, timeout).await?;
        let version_res = match conn
            .call_with_timeout(None, "Browser.getVersion", None, timeout)
            .await
        {
            Ok(v) => v,
            Err(err) => {
                conn.shutdown_graceful(Duration::from_millis(200)).await;
                return Err(err);
            }
        };
        let browser_version = version_res["product"]
            .as_str()
            .and_then(|p| p.split('/').nth(1).or(Some(p)))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let page_dispatchers: TelemetryMap = Arc::new(RwLock::new(HashMap::new()));
        let download_retry_notify = Arc::new(Notify::new());
        let shutting_down = Arc::new(AtomicBool::new(false));
        let browser_rx = conn.subscribe_browser_events();

        let launch_cfg = ChromiumLaunchConfig {
            binary_path: PathBuf::new(),
            user_data_dir: PathBuf::new(),
            headless: true,
            renderer_process_limit: 0,
            js_max_old_space_mb: 0,
            gpu_mem_available_mb: 0,
            gpu: false,
            extra_args: Vec::new(),
            ignore_default_args: IgnoreDefaultArgs::None,
            devtools: false,
            env: BTreeMap::new(),
            proxy_server: None,
            proxy_bypass: None,
            launch_timeout_ms: Some(timeout.as_millis() as u64),
        };

        let engine = Arc::new(Self {
            launch_cfg,
            conn,
            browser_version,
            prewarmed: Arc::new(Mutex::new(VecDeque::new())),
            prewarmed_target: 0,
            persistent_mode: false,
            external_cdp: true,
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

        Ok(engine)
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
            None,
            true,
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

    fn browser_version(&self) -> Option<String> {
        self.browser_version.clone()
    }

    fn is_external_cdp(&self) -> bool {
        self.external_cdp
    }

    fn mark_shutting_down(&self) {
        self.shutting_down.store(true, Ordering::Release);
    }

    async fn discover_existing_contexts(&self) -> Result<Vec<DiscoveredEngineContext>, EngineError> {
        let non_default_ids: Vec<String> = self
            .conn
            .call_with_timeout(None, "Target.getBrowserContexts", None, Duration::from_secs(5))
            .await?["browserContextIds"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().filter(|s| !s.is_empty()).map(ToString::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let non_default_set: HashSet<&str> = non_default_ids.iter().map(String::as_str).collect();

        let targets_res = self
            .conn
            .call_with_timeout(None, "Target.getTargets", None, Duration::from_secs(5))
            .await?;

        let mut default_bctx_id = String::new();
        let mut default_targets: Vec<(String, String)> = Vec::new();
        let mut per_ctx_targets: HashMap<String, Vec<(String, String)>> = HashMap::new();

        if let Some(list) = targets_res["targetInfos"].as_array() {
            for info in list {
                if info["type"].as_str() != Some("page") {
                    continue;
                }
                let tid = info["targetId"].as_str().unwrap_or_default();
                if tid.is_empty() {
                    continue;
                }
                let url = info["url"].as_str().unwrap_or("about:blank").to_string();
                let bctx = info["browserContextId"].as_str().unwrap_or_default();
                if !bctx.is_empty() && non_default_set.contains(bctx) {
                    per_ctx_targets
                        .entry(bctx.to_string())
                        .or_default()
                        .push((tid.to_string(), url));
                } else {
                    if default_bctx_id.is_empty() && !bctx.is_empty() {
                        default_bctx_id = bctx.to_string();
                    }
                    default_targets.push((tid.to_string(), url));
                }
            }
        }

        drop(non_default_set);

        let mut ordered_groups: Vec<(String, bool, Vec<(String, String)>)> =
            Vec::with_capacity(1 + non_default_ids.len());
        ordered_groups.push((default_bctx_id, true, default_targets));
        for ctx_id in non_default_ids {
            let pages = per_ctx_targets.remove(&ctx_id).unwrap_or_default();
            ordered_groups.push((ctx_id, false, pages));
        }

        let mut out = Vec::with_capacity(ordered_groups.len());
        for (bctx_id, is_default, targets) in ordered_groups {
            let known_targets: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(
                targets.iter().map(|(tid, _)| tid.clone()).collect(),
            ));
            let context_sessions = Arc::new(Mutex::new(HashSet::new()));
            let init_scripts = Arc::new(Mutex::new(Vec::new()));
            let extra_headers = Arc::new(Mutex::new(BTreeMap::new()));
            let origin_seeds: OriginSeedMap = Arc::new(Mutex::new(HashMap::new()));
            let target_create_lock = Arc::new(Mutex::new(()));
            let permissions = Arc::new(Mutex::new(BTreeMap::new()));
            let offline = Arc::new(AtomicBool::new(false));
            let geolocation = Arc::new(Mutex::new(None));
            let http_credentials = Arc::new(Mutex::new(None));
            let emulation = Arc::new(Mutex::new(ContextEmulationState::default()));

            let mut attached_pages: Vec<(Box<dyn EngineContext>, String)> =
                Vec::with_capacity(targets.len());
            for (target_id, url) in targets {
                match attach_target_to_slot(
                    &self.conn,
                    &self.page_dispatchers,
                    &self.download_retry_notify,
                    &self.shutting_down,
                    bctx_id.clone(),
                    target_id,
                    is_default,
                )
                .await
                {
                    Ok(slot) => {
                        context_sessions
                            .lock()
                            .await
                            .insert(slot.cdp_session_id.clone());
                        {
                            let mut tel = slot.telemetry.lock().await;
                            tel.origin_seeds = Some(Arc::clone(&origin_seeds));
                            tel.context_init_scripts = Some(Arc::clone(&init_scripts));
                            tel.context_extra_headers = Some(Arc::clone(&extra_headers));
                            tel.context_offline = Some(Arc::clone(&offline));
                            tel.context_geolocation = Some(Arc::clone(&geolocation));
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
                            viewport: Arc::new(Mutex::new(ViewportConfig::default())),
                            owns_browser_context: false,
                            is_default_context: is_default,
                            is_external_attached: true,
                            no_viewport: true,
                            init_scripts: Arc::clone(&init_scripts),
                            extra_headers: Arc::clone(&extra_headers),
                            known_targets: Arc::clone(&known_targets),
                            context_sessions: Arc::clone(&context_sessions),
                            origin_seeds: Arc::clone(&origin_seeds),
                            target_create_lock: Arc::clone(&target_create_lock),
                            headless: self.launch_cfg.headless,
                            binary_path: Arc::from(self.launch_cfg.binary_path.as_path()),
                            permissions: Arc::clone(&permissions),
                            ignore_https_errors: false,
                            offline: Arc::clone(&offline),
                            geolocation: Arc::clone(&geolocation),
                            is_mobile: false,
                            has_touch: false,
                            user_agent: None,
                            http_credentials: Arc::clone(&http_credentials),
                            proxy_credentials: None,
                            proxy_spec: None,
                            javascript_enabled: true,
                            bypass_csp: false,
                            block_service_workers: false,
                            emulation: Arc::clone(&emulation),
                        };
                        attached_pages.push((Box::new(ctx), url));
                    }
                    Err(err) => {
                        warn!("skipping discovered CDP page target during attach: {err}");
                    }
                }
            }

            out.push(DiscoveredEngineContext {
                browser_context_id: bctx_id,
                is_default,
                pages: attached_pages,
            });
        }

        Ok(out)
    }

    async fn health_check(&self) -> Result<EngineHealth, EngineError> {
        let alive = self.conn.health_check();
        let raw_pid = self.conn.pid();
        let pid = (raw_pid > 0).then_some(raw_pid);
        let tree_rss_bytes = if alive && raw_pid > 0 {
            process_tree_rss_bytes_async(raw_pid).await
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
        // Default-context claims (`launchPersistentContext`), per-context `proxy`, and
        // `accept_downloads: false` MUST bypass `self.prewarmed`.
        let use_prewarmed =
            !opts.use_default_context && opts.proxy.is_none() && opts.accept_downloads;
        let slot = if opts.use_default_context {
            attach_default_context_slot(
                &self.conn,
                &self.page_dispatchers,
                &self.download_retry_notify,
                &self.shutting_down,
                opts.accept_downloads,
            )
            .await?
        } else if use_prewarmed {
            let cached = {
                let mut guard = self.prewarmed.lock().await;
                guard.pop_front()
            };
            match cached {
                Some(s) => s,
                None => self.create_raw_slot().await?,
            }
        } else {
            create_slot_standalone(
                &self.conn,
                &self.page_dispatchers,
                &self.download_retry_notify,
                &self.shutting_down,
                opts.proxy.as_ref(),
                opts.accept_downloads,
            )
            .await?
        };

        // Trigger bounded async replenishment without over-provisioning on burst claims.
        if use_prewarmed {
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
                                    None,
                                    true,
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

        let block_sw = opts.service_workers == ServiceWorkersPolicy::Block;
        let mut known = HashSet::new();
        known.insert(slot.target_id.clone());
        let mut sessions = HashSet::new();
        sessions.insert(slot.cdp_session_id.clone());
        let origin_seeds: OriginSeedMap = Arc::new(Mutex::new(HashMap::new()));
        let initial_scripts = if block_sw {
            vec![BLOCK_SERVICE_WORKERS_INIT_SCRIPT.to_string()]
        } else {
            Vec::new()
        };
        let init_scripts = Arc::new(Mutex::new(initial_scripts));
        let extra_headers = Arc::new(Mutex::new(opts.extra_headers.clone()));
        let offline = Arc::new(AtomicBool::new(false));
        let geolocation = Arc::new(Mutex::new(None));
        let proxy_spec = opts.proxy.clone().map(Arc::new);
        let proxy_credentials = extract_proxy_credentials(opts.proxy.as_ref());
        let initial_fetch_params = compute_fetch_enable_params(
            &[],
            opts.http_credentials.as_ref(),
            proxy_credentials.is_some(),
        );
        {
            let mut tel = slot.telemetry.lock().await;
            tel.origin_seeds = Some(Arc::clone(&origin_seeds));
            tel.http_credentials = opts.http_credentials.clone();
            tel.proxy_credentials = proxy_credentials.clone();
            tel.proxy_spec = proxy_spec.clone();
            tel.active_fetch_params = initial_fetch_params.clone();
            tel.context_init_scripts = Some(Arc::clone(&init_scripts));
            tel.context_extra_headers = Some(Arc::clone(&extra_headers));
            tel.context_offline = Some(Arc::clone(&offline));
            tel.context_geolocation = Some(Arc::clone(&geolocation));
            tel.has_touch = opts.has_touch;
            tel.ignore_https_errors = opts.ignore_https_errors;
            tel.user_agent = opts.user_agent.clone();
            tel.javascript_enabled = opts.javascript_enabled;
            tel.bypass_csp = opts.bypass_csp;
            tel.block_service_workers = block_sw;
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
            owns_browser_context: !opts.use_default_context,
            is_default_context: opts.use_default_context,
            is_external_attached: false,
            no_viewport: opts.no_viewport,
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
            http_credentials: Arc::new(Mutex::new(opts.http_credentials.clone())),
            proxy_credentials,
            proxy_spec,
            javascript_enabled: opts.javascript_enabled,
            bypass_csp: opts.bypass_csp,
            block_service_workers: block_sw,
            emulation: Arc::new(Mutex::new(ContextEmulationState::default())),
        };

        let effective_headers =
            merge_always_auth_headers(&opts.extra_headers, opts.http_credentials.as_ref());
        let need_extra_headers = !effective_headers.is_empty();
        let extra_headers_arg = opts.extra_headers;
        let ignore_https_errors = opts.ignore_https_errors;
        let disable_js = !opts.javascript_enabled;
        let bypass_csp = opts.bypass_csp;
        if disable_js {
            ctx.telemetry.lock().await.javascript_enabled = false;
        }

        // Pipeline independent context setup CDP calls in one coalesced burst.
        let sid = Some(ctx.cdp_session_id.as_str());
        let (
            vp_res,
            touch_res,
            ua_res,
            headers_res,
            fetch_res,
            tls_res,
            js_res,
            bypass_csp_res,
            bypass_sw_res,
            block_sw_script_res,
        ) = tokio::join!(
            async {
                if opts.no_viewport {
                    Ok(())
                } else {
                    ctx.apply_viewport(&opts.viewport).await
                }
            },
            async {
                if ctx.has_touch {
                    // Advertise touch support without converting mouse input to touch.
                    // tap() dispatches touch events explicitly and click() needs mouse events.
                    ctx.conn
                        .call(
                            sid,
                            "Emulation.setTouchEmulationEnabled",
                            Some(json!({ "enabled": true, "maxTouchPoints": 1 })),
                        )
                        .await
                        .map(|_| ())
                } else {
                    Ok(())
                }
            },
            async {
                if let Some(ref ua) = ctx.user_agent {
                    ctx.conn
                        .call(
                            sid,
                            "Emulation.setUserAgentOverride",
                            Some(json!({ "userAgent": ua })),
                        )
                        .await
                        .map(|_| ())
                } else {
                    Ok(())
                }
            },
            async {
                if need_extra_headers {
                    ctx.set_extra_headers(extra_headers_arg).await
                } else {
                    Ok(())
                }
            },
            async {
                if let Some(ref fetch_params) = initial_fetch_params {
                    ctx.conn
                        .call(sid, "Fetch.enable", Some(fetch_params.clone()))
                        .await
                        .map(|_| ())
                } else {
                    Ok(())
                }
            },
            async {
                if ignore_https_errors {
                    ctx.conn
                        .call(
                            sid,
                            "Security.setIgnoreCertificateErrors",
                            Some(json!({ "ignore": true })),
                        )
                        .await
                        .map(|_| ())
                } else {
                    Ok(())
                }
            },
            async {
                if disable_js {
                    ctx.conn
                        .call(
                            sid,
                            "Emulation.setScriptExecutionDisabled",
                            Some(json!({ "value": true })),
                        )
                        .await
                        .map(|_| ())
                } else {
                    Ok(())
                }
            },
            async {
                if bypass_csp {
                    ctx.conn
                        .call(sid, "Page.setBypassCSP", Some(json!({ "enabled": true })))
                        .await
                        .map(|_| ())
                } else {
                    Ok(())
                }
            },
            async {
                if block_sw {
                    ctx.conn
                        .call(
                            sid,
                            "Network.setBypassServiceWorker",
                            Some(json!({ "bypass": true })),
                        )
                        .await
                        .map(|_| ())
                } else {
                    Ok(())
                }
            },
            async {
                if block_sw {
                    ctx.conn
                        .call(
                            sid,
                            "Page.addScriptToEvaluateOnNewDocument",
                            Some(json!({ "source": BLOCK_SERVICE_WORKERS_INIT_SCRIPT })),
                        )
                        .await
                        .map(|_| ())
                } else {
                    Ok(())
                }
            },
        );
        vp_res?;
        touch_res?;
        ua_res?;
        headers_res?;
        fetch_res?;
        tls_res?;
        js_res?;
        bypass_csp_res?;
        bypass_sw_res?;
        block_sw_script_res?;

        Ok(Box::new(ctx))
    }

    async fn shutdown(&self) -> Result<(), EngineError> {
        self.shutting_down.store(true, Ordering::Release);
        if let Some(trace) = self.active_trace.lock().await.take() {
            let _ = trace.cancel_tx.send(());
            trace.collector.abort();
        }
        self.browser_raw_sessions.lock().await.clear();
        if self.external_cdp {
            self.conn.shutdown_graceful(Duration::from_millis(200)).await;
            return Ok(());
        }
        let _ = self
            .conn
            .call_with_timeout(None, "Browser.close", None, Duration::from_secs(2))
            .await;
        let grace = if self.persistent_mode {
            Duration::from_secs(3)
        } else {
            Duration::from_millis(500)
        };
        self.conn.shutdown_graceful(grace).await;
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
        sessions.insert(id.clone(), Arc::new(RawCdpSession::new(rx, None)));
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
        if session.is_detached() {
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
        Ok(session.poll(after_seq, timeout_ms).await)
    }

    async fn browser_cdp_session_detach(&self, cdp_session_id: &str) -> Result<(), EngineError> {
        let session = self.browser_raw_sessions.lock().await.remove(cdp_session_id);
        if let Some(session) = session {
            session.mark_detached();
        }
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
            // Serialize each trace event once directly into the final JSON buffer instead of
            // measuring with `to_string` and re-serializing all events on `stopTracing()`.
            let mut out = Vec::with_capacity(64 * 1024);
            out.extend_from_slice(br#"{"traceEvents":["#);
            let mut first = true;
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
                                                let prev_len = out.len();
                                                if !first {
                                                    out.push(b',');
                                                }
                                                if serde_json::to_writer(&mut out, item).is_err() {
                                                    out.truncate(prev_len);
                                                    continue;
                                                }
                                                if out.len() > MAX_BROWSER_TRACE_BYTES {
                                                    out.truncate(prev_len);
                                                    warn!(
                                                        "browser tracing exceeded {MAX_BROWSER_TRACE_BYTES} byte cap; dropping further trace chunks"
                                                    );
                                                    truncated = true;
                                                    break;
                                                }
                                                first = false;
                                            }
                                        }
                                    }
                                } else if ev.method == "Tracing.tracingComplete" {
                                    out.extend_from_slice(b"]}");
                                    return Ok(out);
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

        let trace_bytes = match tokio::time::timeout(Duration::from_secs(30), collector).await {
            Ok(Ok(Ok(bytes))) => bytes,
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

        Ok(trace_bytes)
    }
}

async fn create_slot_standalone(
    conn: &Arc<CdpConnection>,
    dispatchers: &TelemetryMap,
    download_retry_notify: &Arc<Notify>,
    shutting_down: &Arc<AtomicBool>,
    proxy: Option<&ProxySpec>,
    accept_downloads: bool,
) -> Result<PrewarmedSlot, EngineError> {
    let mut create_params = json!({ "disposeOnDetach": true });
    if let Some(p) = proxy {
        create_params["proxyServer"] = json!(p.server);
        if let Some(ref bypass) = p.bypass {
            let formatted = format_cdp_proxy_bypass_list(bypass);
            if !formatted.is_empty() {
                create_params["proxyBypassList"] = json!(formatted);
            }
        }
    }
    let ctx_res = conn
        .call(None, "Target.createBrowserContext", Some(create_params))
        .await?;
    let browser_context_id = ctx_res["browserContextId"]
        .as_str()
        .ok_or_else(|| EngineError::Internal("missing browserContextId".into()))?
        .to_string();

    // Downloads are stored (named by guid) in a directory private to this context unless
    // `acceptDownloads: false` explicitly denies them. The browser handles its commands one at
    // a time, and under parallel test workers each waits its turn: commands that do not depend
    // on each other are sent together, as Playwright does.
    let download_params = if accept_downloads {
        let dir = download_dir(&browser_context_id);
        let _ = std::fs::create_dir_all(&dir);
        json!({
            "behavior": "allowAndName",
            "browserContextId": browser_context_id,
            "downloadPath": dir.to_string_lossy(),
            "eventsEnabled": true,
        })
    } else {
        json!({
            "behavior": "deny",
            "browserContextId": browser_context_id,
            "eventsEnabled": false,
        })
    };
    let (target_res, download_res) = tokio::join!(
        conn.call(
            None,
            "Target.createTarget",
            Some(json!({
                "url": "about:blank",
                "browserContextId": browser_context_id,
            })),
        ),
        conn.call(None, "Browser.setDownloadBehavior", Some(download_params)),
    );
    let target_res = target_res?;
    download_res?;
    let target_id = target_res["targetId"]
        .as_str()
        .ok_or_else(|| EngineError::Internal("missing targetId".into()))?
        .to_string();

    attach_target_to_slot(
        conn,
        dispatchers,
        download_retry_notify,
        shutting_down,
        browser_context_id,
        target_id,
        false,
    )
    .await
}

async fn attach_default_context_slot(
    conn: &Arc<CdpConnection>,
    dispatchers: &TelemetryMap,
    download_retry_notify: &Arc<Notify>,
    shutting_down: &Arc<AtomicBool>,
    accept_downloads: bool,
) -> Result<PrewarmedSlot, EngineError> {
    let download_params = if accept_downloads {
        let dir = download_dir("");
        let _ = std::fs::create_dir_all(&dir);
        json!({
            "behavior": "allowAndName",
            "downloadPath": dir.to_string_lossy(),
            "eventsEnabled": true,
        })
    } else {
        json!({
            "behavior": "deny",
            "eventsEnabled": false,
        })
    };
    let _ = conn
        .call(None, "Browser.setDownloadBehavior", Some(download_params))
        .await;

    let non_default_ids: HashSet<String> = conn
        .call_with_timeout(None, "Target.getBrowserContexts", None, Duration::from_secs(5))
        .await
        .ok()
        .and_then(|v| {
            v["browserContextIds"].as_array().map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().filter(|s| !s.is_empty()).map(ToString::to_string))
                    .collect()
            })
        })
        .unwrap_or_default();

    let mut existing_page: Option<(String, String)> = None;
    if let Ok(targets) = conn
        .call_with_timeout(None, "Target.getTargets", None, Duration::from_secs(5))
        .await
    {
        if let Some(list) = targets["targetInfos"].as_array() {
            for info in list {
                if info["type"].as_str() != Some("page") {
                    continue;
                }
                let tid = info["targetId"].as_str().unwrap_or_default();
                if tid.is_empty() {
                    continue;
                }
                let bctx = info["browserContextId"].as_str().unwrap_or_default();
                if bctx.is_empty() || !non_default_ids.contains(bctx) {
                    existing_page = Some((bctx.to_string(), tid.to_string()));
                    break;
                }
            }
        }
    }

    let (browser_context_id, target_id) = match existing_page {
        Some(found) => found,
        None => {
            let target_res = conn
                .call(None, "Target.createTarget", Some(json!({ "url": "about:blank" })))
                .await?;
            let tid = target_res["targetId"]
                .as_str()
                .ok_or_else(|| EngineError::Internal("missing targetId".into()))?
                .to_string();
            (String::new(), tid)
        }
    };

    attach_target_to_slot(
        conn,
        dispatchers,
        download_retry_notify,
        shutting_down,
        browser_context_id,
        target_id,
        true,
    )
    .await
}

async fn attach_target_to_slot(
    conn: &Arc<CdpConnection>,
    dispatchers: &TelemetryMap,
    download_retry_notify: &Arc<Notify>,
    shutting_down: &Arc<AtomicBool>,
    browser_context_id: String,
    target_id: String,
    is_default_context: bool,
) -> Result<PrewarmedSlot, EngineError> {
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
    telemetry_state.is_default_context = is_default_context;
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
    let (page, runtime, network, dom, log_dom, bootstrap, ()) = tokio::join!(
        conn.call(sid, "Page.enable", None),
        conn.call(sid, "Runtime.enable", None),
        conn.call(sid, "Network.enable", None),
        conn.call(sid, "DOM.enable", None),
        conn.call(sid, "Log.enable", None),
        crate::isolated_world::register_target_bootstraps(conn, &cdp_session_id),
        prime_target_activity(conn, &cdp_session_id),
    );
    let init_res = page
        .and(runtime)
        .and(network)
        .and(dom)
        .and(log_dom)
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

