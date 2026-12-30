use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use playright_engine::{
    parse_png_dimensions, parse_webp_dimensions, shared as engine_shared, ActionPointResult,
    AssertionOutcome, BrowserEngine, CachedPatternMatcher, CaptureOptions, CapturedFrame,
    ContextOptions, CookieRecord, EngineCapabilities, EngineContext, EngineError, EngineHealth,
    EnginePage, EngineRawEvent, FormFieldDraft, GlobSetMatcher, HitGuard, HitTarget,
    InteractiveElementRaw, LifecycleState, LocatorMode, MediaEmulationState as MediaEmulation,
    NavigationOutcome, NavigationSignal, NavigationSignals, OriginStorageSnapshot, ScreencastFrame,
    SettleStateSnapshot, BLOCK_SERVICE_WORKERS_INIT_SCRIPT,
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

use crate::launcher::{process_tree_rss_bytes_async, ChromiumLaunchConfig};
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

        let engine = Arc::new(Self {
            launch_cfg,
            conn: conn.clone(),
            browser_version,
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

    async fn health_check(&self) -> Result<EngineHealth, EngineError> {
        let alive = self.conn.health_check();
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
        // Per-context `proxy` (`Target.createBrowserContext` params) and `accept_downloads: false`
        // MUST bypass `self.prewarmed` so the browser context is created with exact isolation settings.
        let use_prewarmed = opts.proxy.is_none() && opts.accept_downloads;
        let slot = if use_prewarmed {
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
            ctx.apply_viewport(&opts.viewport),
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

