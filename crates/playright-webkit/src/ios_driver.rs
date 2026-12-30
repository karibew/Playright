//! iOS Simulator Safari driver (`EngineKind::IosSafari`).
//!
//! ## Architecture
//! On macOS, `IosSafariDriver` pairs:
//! 1. **Real `xcrun simctl` Simulator lifecycle** (`ios_simulator.rs`): discovers available iOS
//!    Simulator devices (honoring `PLAYRIGHT_IOS_UDID` or picking the first booted/available
//!    iPhone Simulator), boots the simulator and waits for `simctl bootstatus -b`, syncs
//!    `http://` / `https://` navigations into Mobile Safari via `simctl openurl`, and supports
//!    real Simulator screen captures via `simctl io <udid> screenshot --type=png` (enabled via
//!    `PLAYRIGHT_IOS_SIM_SCREENSHOT=1` or directly via `playright ios screenshot`).
//! 2. **Native macOS `WKWebView` execution (`WebKitEngine`)**: executes DOM queries, JS
//!    evaluation, locators, assertions, network/cookie isolation, and Set-of-Mark snapshots
//!    inside Apple's WebKit engine with iOS Mobile Safari viewport, DPR, touch, user-agent,
//!    and safe-area emulation injected as an init script.
//!
//! If Xcode Command Line Tools or an iOS Simulator runtime is not installed on macOS, launch
//! fails cleanly with an actionable `ErrorCode::EngineUnavailable` error.
//!
//! On non-macOS platforms (Linux), `IosSafariDriver` compiles as a zero-warning stub that
//! returns `ErrorCode::UnsupportedByEngine`.

#[cfg(target_os = "macos")]
mod macos {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use async_trait::async_trait;
    use playright_engine::{
        parse_png_dimensions, ActionPointResult, AssertionOutcome, BrowserEngine, CaptureOptions,
        CapturedFrame, ContextOptions, CookieRecord, ElementBoundingBox, EngineCapabilities,
        EngineContext, EngineError, EngineHealth, EnginePage, EngineRawEvent, FormFieldDraft,
        HitGuard, InteractiveElementRaw, LifecycleState, LocatorMode, NavigationOutcome,
        NavigationSignals, OriginStorageSnapshot, ScreencastFrame, ScrollSnapshot,
        SettleStateSnapshot,
    };
    use playright_protocol::{
        EngineKind, ExposedBindingCallPayload, FileChooserPayloadFile, FrameInfo, GeolocationSpec,
        HandleArg, HandlePropertyEntry, InterceptedDialogPayload, InterceptedFileChooserPayload,
        InterceptedRequestPayload, LocatorAssertionKind, LocatorChain, LocatorQueryKind,
        MouseButton, PageAssertionKind, PdfOpts, RemoteHandleDescriptor, RouteResolution,
        SelectOptionSpec, ViewportConfig, WorkerTargetInfo,
    };
    use tokio::sync::{broadcast, mpsc, Mutex};
    use tracing::debug;

    use crate::engine::WebKitEngine;
    use crate::ios_simulator::{
        boot_simulator, list_ios_simulators, open_url_in_simulator, screenshot_simulator_bytes,
        select_simulator, shutdown_simulator, validate_simulator_url, IosSimulatorDevice,
    };

    const DEFAULT_IPHONE_UA: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) \
        AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1";
    const DEFAULT_IPAD_UA: &str = "Mozilla/5.0 (iPad; CPU OS 18_0 like Mac OS X) \
        AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1";

    fn default_ios_viewport(device: &IosSimulatorDevice) -> ViewportConfig {
        if device.name.to_ascii_lowercase().contains("ipad") {
            ViewportConfig {
                width: 834,
                height: 1194,
                device_scale_factor: 2.0,
            }
        } else {
            ViewportConfig {
                width: 393,
                height: 852,
                device_scale_factor: 3.0,
            }
        }
    }

    fn default_ios_user_agent(device: &IosSimulatorDevice) -> String {
        if device.name.to_ascii_lowercase().contains("ipad") {
            DEFAULT_IPAD_UA.to_string()
        } else {
            DEFAULT_IPHONE_UA.to_string()
        }
    }

    fn ios_emulation_init_script(
        user_agent: &str,
        viewport: &ViewportConfig,
        device: &IosSimulatorDevice,
    ) -> String {
        let ua_json = serde_json::to_string(user_agent).unwrap_or_else(|_| "\"\"".to_string());
        let platform = if device.name.to_ascii_lowercase().contains("ipad") {
            "iPad"
        } else {
            "iPhone"
        };
        let dpr = viewport.device_scale_factor.max(1.0);
        let width = viewport.width;
        let height = viewport.height;
        // Inject iOS Mobile Safari navigator/touch/screen/safe-area properties before app scripts run.
        format!(
            r#"(() => {{
  try {{
    const ua = {ua_json};
    const define = (obj, prop, val) => {{
      try {{
        Object.defineProperty(obj, prop, {{ get: () => val, configurable: true }});
      }} catch (_) {{}}
    }};
    define(navigator, 'userAgent', ua);
    define(navigator, 'platform', '{platform}');
    define(navigator, 'maxTouchPoints', 5);
    if (!('ontouchstart' in window)) {{
      try {{ Object.defineProperty(window, 'ontouchstart', {{ value: null, writable: true, configurable: true }}); }} catch (_) {{}}
    }}
    define(window, 'devicePixelRatio', {dpr});
    if (window.screen) {{
      define(window.screen, 'width', {width});
      define(window.screen, 'height', {height});
      define(window.screen, 'availWidth', {width});
      define(window.screen, 'availHeight', {height});
    }}
    const applySafeArea = () => {{
      const root = document.documentElement;
      if (root && root.style) {{
        root.style.setProperty('--playright-ios-safe-area-top', '59px');
        root.style.setProperty('--playright-ios-safe-area-bottom', '34px');
      }}
    }};
    if (document.documentElement) {{
      applySafeArea();
    }} else {{
      document.addEventListener('DOMContentLoaded', applySafeArea, {{ once: true }});
    }}
  }} catch (_) {{}}
}})();"#
        )
    }

    pub struct IosSafariDriver {
        webkit: Arc<WebKitEngine>,
        device: IosSimulatorDevice,
        booted_by_driver: bool,
        runtime_dir: PathBuf,
    }

    impl IosSafariDriver {
        pub fn helper_pid(&self) -> Option<u32> {
            self.webkit.helper_pid()
        }

        pub fn simulator_device(&self) -> &IosSimulatorDevice {
            &self.device
        }

        pub async fn launch(runtime_dir: &Path) -> Result<Arc<Self>, EngineError> {
            let preferred = std::env::var("PLAYRIGHT_IOS_UDID")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());

            let devices = list_ios_simulators().await?;
            let selected = select_simulator(&devices, preferred.as_deref())?.clone();
            let was_booted = selected.is_booted();
            let device = if was_booted {
                selected
            } else {
                boot_simulator(&selected.udid).await?
            };

            let webkit = match WebKitEngine::launch(runtime_dir).await {
                Ok(w) => w,
                Err(err) => {
                    if !was_booted
                        && std::env::var("PLAYRIGHT_IOS_KEEP_BOOTED").as_deref() != Ok("1")
                    {
                        let _ = shutdown_simulator(&device.udid).await;
                    }
                    return Err(err);
                }
            };

            Ok(Arc::new(Self {
                webkit,
                device,
                booted_by_driver: !was_booted,
                runtime_dir: runtime_dir.to_path_buf(),
            }))
        }
    }

    #[async_trait]
    impl BrowserEngine for IosSafariDriver {
        fn kind(&self) -> EngineKind {
            EngineKind::IosSafari
        }

        fn capabilities(&self) -> EngineCapabilities {
            self.webkit.capabilities()
        }

        async fn health_check(&self) -> Result<EngineHealth, EngineError> {
            self.webkit.health_check().await
        }

        async fn claim_context(
            &self,
            opts: ContextOptions,
        ) -> Result<Box<dyn EngineContext>, EngineError> {
            let effective_viewport = if opts.viewport == ViewportConfig::default() {
                default_ios_viewport(&self.device)
            } else {
                opts.viewport.clone()
            };
            let effective_ua = opts
                .user_agent
                .clone()
                .unwrap_or_else(|| default_ios_user_agent(&self.device));

            // IosSafariContext injects its own iOS-specific UA/touch/screen/safe-area init script,
            // so keep desktop WebKit's generic mobile/touch/UA overrides disabled here.
            let webkit_opts = ContextOptions {
                viewport: effective_viewport.clone(),
                extra_headers: opts.extra_headers,
                ignore_https_errors: opts.ignore_https_errors,
                is_mobile: false,
                has_touch: false,
                user_agent: None,
                http_credentials: opts.http_credentials,
                javascript_enabled: opts.javascript_enabled,
                accept_downloads: opts.accept_downloads,
                offline: opts.offline,
                proxy: opts.proxy,
                bypass_csp: opts.bypass_csp,
                service_workers: opts.service_workers,
                use_default_context: opts.use_default_context,
                no_viewport: opts.no_viewport,
            };

            let inner = self.webkit.claim_context(webkit_opts).await?;
            let init_js = ios_emulation_init_script(&effective_ua, &effective_viewport, &self.device);
            inner.add_init_script(&init_js).await?;

            Ok(Box::new(IosSafariContext {
                inner,
                udid: self.device.udid.clone(),
                runtime_dir: self.runtime_dir.clone(),
                viewport: Arc::new(Mutex::new(effective_viewport)),
            }))
        }

        async fn shutdown(&self) -> Result<(), EngineError> {
            self.webkit.shutdown().await?;
            if self.booted_by_driver
                && std::env::var("PLAYRIGHT_IOS_KEEP_BOOTED").as_deref() != Ok("1")
            {
                let _ = shutdown_simulator(&self.device.udid).await;
            }
            Ok(())
        }
    }

    /// Generates `#[async_trait] impl $trait for $ty` combining custom overrides with concise
    /// 1:1 sync/async delegations to `self.$field`. Expanding `#[async_trait]` inside the macro
    /// ensures the proc macro transforms all generated `async fn` items.
    macro_rules! impl_delegated_trait {
        (
            impl $trait:ident for $ty:ident via $field:ident {
                custom { $($custom:tt)* }
                sync {
                    $( fn $s_name:ident(&self $(, $s_arg:ident : $s_ty:ty )* $(,)?) -> $s_ret:ty; )*
                }
                async {
                    $( fn $a_name:ident(&self $(, $a_arg:ident : $a_ty:ty )* $(,)?) -> $a_ret:ty; )*
                }
            }
        ) => {
            #[async_trait]
            impl $trait for $ty {
                $($custom)*
                $(
                    fn $s_name(&self $(, $s_arg : $s_ty )*) -> $s_ret {
                        self.$field.$s_name($($s_arg),*)
                    }
                )*
                $(
                    async fn $a_name(&self $(, $a_arg : $a_ty )*) -> $a_ret {
                        self.$field.$a_name($($a_arg),*).await
                    }
                )*
            }
        };
    }

    struct IosSafariContext {
        inner: Box<dyn EngineContext>,
        udid: String,
        runtime_dir: PathBuf,
        viewport: Arc<Mutex<ViewportConfig>>,
    }

    impl_delegated_trait! {
        impl EngineContext for IosSafariContext via inner {
            custom {
                async fn primary_page(&self) -> Result<Box<dyn EnginePage>, EngineError> {
                    let inner_page = self.inner.primary_page().await?;
                    Ok(Box::new(IosSafariPage {
                        inner: inner_page,
                        udid: self.udid.clone(),
                        runtime_dir: self.runtime_dir.clone(),
                        viewport: Arc::clone(&self.viewport),
                    }))
                }

                async fn new_page_context(&self) -> Result<Box<dyn EngineContext>, EngineError> {
                    let child = self.inner.new_page_context().await?;
                    let vp = self.viewport.lock().await.clone();
                    Ok(Box::new(IosSafariContext {
                        inner: child,
                        udid: self.udid.clone(),
                        runtime_dir: self.runtime_dir.clone(),
                        viewport: Arc::new(Mutex::new(vp)),
                    }))
                }

                async fn claim_popup_context(
                    &self,
                    timeout_ms: u64,
                ) -> Result<Option<Box<dyn EngineContext>>, EngineError> {
                    let maybe = self.inner.claim_popup_context(timeout_ms).await?;
                    let vp = self.viewport.lock().await.clone();
                    Ok(maybe.map(|child| {
                        Box::new(IosSafariContext {
                            inner: child,
                            udid: self.udid.clone(),
                            runtime_dir: self.runtime_dir.clone(),
                            viewport: Arc::new(Mutex::new(vp)),
                        }) as Box<dyn EngineContext>
                    }))
                }
            }
            sync {
                fn context_id(&self) -> &str;
            }
            async {
                fn set_cookies(&self, cookies: Vec<CookieRecord>) -> Result<(), EngineError>;
                fn get_cookies(&self) -> Result<Vec<CookieRecord>, EngineError>;
                fn add_init_script(&self, script: &str) -> Result<(), EngineError>;
                fn seed_storage_origins(&self, origins: Vec<(String, Vec<(String, String)>)>) -> Result<(), EngineError>;
                fn set_extra_headers(&self, headers: BTreeMap<String, String>) -> Result<(), EngineError>;
                fn clear_cookies(&self) -> Result<(), EngineError>;
                fn delete_cookies(&self, cookies: Vec<playright_protocol::CookieDeleteSpec>) -> Result<(), EngineError>;
                fn grant_permissions(&self, permissions: &[String], origin: Option<&str>) -> Result<(), EngineError>;
                fn clear_permissions(&self) -> Result<(), EngineError>;
                fn set_offline(&self, offline: bool) -> Result<(), EngineError>;
                fn set_geolocation(&self, geolocation: Option<GeolocationSpec>) -> Result<(), EngineError>;
                fn set_http_credentials(&self, http_credentials: Option<playright_protocol::HttpCredentialsSpec>) -> Result<(), EngineError>;
                fn dispose(&self) -> Result<(), EngineError>;
            }
        }
    }

    struct IosSafariPage {
        inner: Box<dyn EnginePage>,
        udid: String,
        runtime_dir: PathBuf,
        viewport: Arc<Mutex<ViewportConfig>>,
    }

    impl_delegated_trait! {
        impl EnginePage for IosSafariPage via inner {
            custom {
                async fn navigate(&self, url: &str, timeout_ms: u64) -> Result<NavigationOutcome, EngineError> {
                    self.navigate_with_referer(url, None, timeout_ms).await
                }

                async fn navigate_with_referer(
                    &self,
                    url: &str,
                    referer: Option<&str>,
                    timeout_ms: u64,
                ) -> Result<NavigationOutcome, EngineError> {
                    let outcome = self.inner.navigate_with_referer(url, referer, timeout_ms).await?;
                    if validate_simulator_url(url).is_ok()
                        && std::env::var("PLAYRIGHT_IOS_SKIP_OPENURL").as_deref() != Ok("1")
                    {
                        if let Err(err) = open_url_in_simulator(&self.udid, url).await {
                            debug!("ios-safari simctl openurl sync skipped for {url}: {err}");
                        }
                    }
                    Ok(outcome)
                }

                async fn set_viewport(&self, viewport: ViewportConfig) -> Result<(), EngineError> {
                    *self.viewport.lock().await = viewport.clone();
                    self.inner.set_viewport(viewport).await
                }

                async fn touchscreen_tap(&self, x: f64, y: f64) -> Result<(), EngineError> {
                    let touch_js = format!(
                        r#"(() => {{
  const el = document.elementFromPoint({x}, {y});
  if (!el) return false;
  try {{
    const evInit = {{ bubbles: true, cancelable: true, view: window }};
    el.dispatchEvent(new Event('touchstart', evInit));
    el.dispatchEvent(new Event('touchend', evInit));
  }} catch (_) {{}}
  return true;
}})()"#
                    );
                    let _ = self.inner.eval_internal_json(&touch_js, false).await;
                    self.inner.mouse_click(x, y, MouseButton::Left, 1).await
                }

                async fn capture_frame(&self, opts: CaptureOptions) -> Result<CapturedFrame, EngineError> {
                    if !opts.full_page
                        && std::env::var("PLAYRIGHT_IOS_SIM_SCREENSHOT").as_deref() == Ok("1")
                    {
                        let bytes = screenshot_simulator_bytes(&self.udid, &self.runtime_dir).await?;
                        let vp = self.viewport.lock().await.clone();
                        let (width, height) = parse_png_dimensions(&bytes).unwrap_or((vp.width, vp.height));
                        return Ok(CapturedFrame::Png {
                            bytes,
                            width,
                            height,
                            css_width: vp.width,
                            css_height: vp.height,
                        });
                    }
                    self.inner.capture_frame(opts).await
                }
            }
            sync {
                fn page_id(&self) -> &str;
                fn subscribe_events(&self) -> broadcast::Receiver<EngineRawEvent>;
                fn navigation_signals(&self) -> Box<dyn NavigationSignals + '_>;
            }
            async {
                fn set_content(&self, html: &str, wait_until: &str, timeout_ms: u64) -> Result<(), EngineError>;
                fn go_back(&self, timeout_ms: u64) -> Result<bool, EngineError>;
                fn go_forward(&self, timeout_ms: u64) -> Result<bool, EngineError>;
                fn reload(&self, timeout_ms: u64) -> Result<(), EngineError>;
                fn set_lifecycle_state(&self, state: LifecycleState) -> Result<(), EngineError>;
                fn current_url(&self) -> Result<String, EngineError>;
                fn current_title(&self) -> Result<String, EngineError>;
                fn eval_json(&self, script: &str, await_promise: bool) -> Result<serde_json::Value, EngineError>;
                fn eval_internal_json(&self, script: &str, await_promise: bool) -> Result<serde_json::Value, EngineError>;
                fn set_allow_popups(&self, enabled: bool) -> Result<(), EngineError>;
                fn add_page_init_script(&self, script: &str) -> Result<(), EngineError>;
                fn set_extra_headers(&self, headers: BTreeMap<String, String>) -> Result<(), EngineError>;
                fn extract_interactive(&self, full_page: bool, max_badges: usize) -> Result<Vec<InteractiveElementRaw>, EngineError>;
                fn check_actionability(&self, backend_node_id: Option<i64>, fallback_css: Option<&str>, role_name: Option<(&str, &str)>, text_query: Option<&str>, force: bool, timeout_ms: u64) -> Result<ActionPointResult, EngineError>;
                fn mouse_move(&self, x: f64, y: f64) -> Result<(), EngineError>;
                fn cancel_download(&self, download_id: &str) -> Result<(), EngineError>;
                fn set_modifiers(&self, modifiers: &[String]) -> Result<(), EngineError>;
                fn held_modifiers(&self) -> Vec<String>;
                fn mouse_move_steps(&self, x: f64, y: f64, steps: u32) -> Result<(), EngineError>;
                fn mouse_down(&self, button: MouseButton, click_count: u8) -> Result<(), EngineError>;
                fn mouse_up(&self, button: MouseButton, click_count: u8) -> Result<(), EngineError>;
                fn mouse_wheel(&self, delta_x: f64, delta_y: f64) -> Result<(), EngineError>;
                fn mouse_click(&self, x: f64, y: f64, button: MouseButton, click_count: u8) -> Result<(), EngineError>;
                fn mouse_click_with_delay(&self, x: f64, y: f64, button: MouseButton, click_count: u8, delay_ms: u64) -> Result<(), EngineError>;
                fn mouse_click_with_delay_deadline(&self, x: f64, y: f64, button: MouseButton, click_count: u8, delay_ms: u64, deadline: tokio::time::Instant) -> Result<(), EngineError>;
                fn fill_target(&self, x: f64, y: f64, backend_node_id: Option<i64>, fallback_css: Option<&str>, value: &str, clear: bool) -> Result<(), EngineError>;
                fn fill_target_with_force(&self, x: f64, y: f64, backend_node_id: Option<i64>, fallback_css: Option<&str>, value: &str, clear: bool, force: bool) -> Result<(), EngineError>;
                fn type_text(&self, text: &str, delay_ms: u64) -> Result<(), EngineError>;
                fn key_press(&self, key_chord: &str) -> Result<(), EngineError>;
                fn key_down(&self, key: &str) -> Result<(), EngineError>;
                fn key_up(&self, key: &str) -> Result<(), EngineError>;
                fn insert_text(&self, text: &str) -> Result<(), EngineError>;
                fn select_options(&self, backend_node_id: Option<i64>, fallback_css: Option<&str>, specs: &[SelectOptionSpec], fallback_values: &[String]) -> Result<Vec<String>, EngineError>;
                fn set_checked(&self, x: f64, y: f64, backend_node_id: Option<i64>, fallback_css: Option<&str>, checked: bool) -> Result<(), EngineError>;
                fn set_input_files(&self, backend_node_id: Option<i64>, fallback_css: Option<&str>, files: Vec<PathBuf>) -> Result<(), EngineError>;
                fn capture_frame_webp(&self, opts: CaptureOptions, quality: u8) -> Result<Option<(Vec<u8>, u32, u32)>, EngineError>;
                fn capture_trace_jpeg(&self, quality: u8) -> Result<Option<String>, EngineError>;
                fn capture_page_state(&self) -> Result<(Vec<OriginStorageSnapshot>, ScrollSnapshot, Vec<FormFieldDraft>, bool), EngineError>;
                fn extract_framework_overlay(&self) -> Result<Option<(String, String)>, EngineError>;
                fn wait_for_raf(&self, count: u8) -> Result<(), EngineError>;
                fn settle_probe(&self, ignore_patterns: &[String]) -> Result<SettleStateSnapshot, EngineError>;
                fn committed_url(&self) -> Option<(String, u64)>;
                fn guard_hit_target(&self) -> Result<Option<Box<dyn HitGuard + '_>>, EngineError>;
                fn document_http_status(&self) -> Option<u16>;
                fn target_is_secret(&self, backend_node_id: Option<i64>, fallback_css: Option<&str>) -> Result<bool, EngineError>;
                fn focused_field_is_secret(&self, after_press: bool) -> Result<bool, EngineError>;
                fn response_body(&self, request_id: &str) -> Result<(String, bool), EngineError>;
                fn emulate_media(&self, media: Option<&str>, color_scheme: Option<&str>, reduced_motion: Option<&str>, forced_colors: Option<&str>, contrast: Option<&str>) -> Result<(), EngineError>;
                fn print_to_pdf(&self, opts: &PdfOpts) -> Result<Vec<u8>, EngineError>;
                fn start_screencast(&self, max_width: u32, max_height: u32, quality: u8) -> Result<Option<mpsc::Receiver<ScreencastFrame>>, EngineError>;
                fn stop_screencast(&self) -> Result<(), EngineError>;
                fn apply_emulation(&self, color_scheme: Option<&str>, locale: Option<&str>, timezone_id: Option<&str>) -> Result<(), EngineError>;
                fn resolve_strict_locator_for_action(&self, chain: &LocatorChain, mode: LocatorMode, timeout_ms: u64, position: Option<(f64, f64)>) -> Result<ActionPointResult, EngineError>;
                fn query_locator(&self, chain: Option<&LocatorChain>, query: &LocatorQueryKind, timeout_ms: u64) -> Result<serde_json::Value, EngineError>;
                fn eval_locator_assertion(&self, chain: &LocatorChain, assertion: &LocatorAssertionKind, negate: bool, timeout_ms: u64) -> Result<AssertionOutcome, EngineError>;
                fn eval_page_assertion(&self, assertion: &PageAssertionKind, negate: bool, timeout_ms: u64) -> Result<AssertionOutcome, EngineError>;
                fn locator_bounding_boxes(&self, chains: &[LocatorChain]) -> Result<Vec<Option<ElementBoundingBox>>, EngineError>;
                fn locator_all_bounding_boxes(&self, chains: &[LocatorChain], full_page: bool) -> Result<Vec<ElementBoundingBox>, EngineError>;
                fn extract_resilient_ts_locator(&self, backend_node_id: Option<i64>, fallback_css: Option<&str>) -> Result<Option<String>, EngineError>;
                fn set_fetch_patterns(&self, patterns: Vec<String>) -> Result<(), EngineError>;
                fn poll_route_intercept(&self, timeout_ms: u64) -> Result<Option<InterceptedRequestPayload>, EngineError>;
                fn resolve_route_intercept(&self, intercept_id: &str, resolution: RouteResolution) -> Result<(), EngineError>;
                fn mouse_drag(&self, sx: f64, sy: f64, tx: f64, ty: f64, steps: u8) -> Result<(), EngineError>;
                fn set_dialog_interception(&self, enabled: bool) -> Result<(), EngineError>;
                fn poll_dialog(&self, timeout_ms: u64) -> Result<Option<InterceptedDialogPayload>, EngineError>;
                fn resolve_dialog(&self, dialog_id: &str, accept: bool, prompt_text: Option<&str>) -> Result<(), EngineError>;
                fn set_file_chooser_interception(&self, enabled: bool) -> Result<(), EngineError>;
                fn poll_file_chooser(&self, timeout_ms: u64) -> Result<Option<InterceptedFileChooserPayload>, EngineError>;
                fn resolve_file_chooser(&self, chooser_id: &str, files: Vec<PathBuf>, payloads: Vec<FileChooserPayloadFile>) -> Result<(), EngineError>;
                fn expose_binding(&self, name: &str) -> Result<(), EngineError>;
                fn poll_exposed_binding(&self, timeout_ms: u64) -> Result<Option<ExposedBindingCallPayload>, EngineError>;
                fn resolve_exposed_binding(&self, call_id: &str, result: Option<serde_json::Value>, has_result: bool, error: Option<&str>, error_stack: Option<&str>) -> Result<(), EngineError>;
                fn bring_to_front(&self) -> Result<(), EngineError>;
                fn list_workers(&self) -> Result<Vec<WorkerTargetInfo>, EngineError>;
                fn list_service_workers(&self) -> Result<Vec<WorkerTargetInfo>, EngineError>;
                fn eval_in_worker(&self, worker_id: &str, expression: &str, await_promise: bool) -> Result<serde_json::Value, EngineError>;
                fn list_frames(&self) -> Result<Vec<FrameInfo>, EngineError>;
                fn eval_in_frame(&self, frame_id: &str, expression: &str, await_promise: bool, timeout_ms: Option<u64>) -> Result<serde_json::Value, EngineError>;
                fn eval_in_frame_main_world(&self, frame_id: &str, expression: &str, await_promise: bool, timeout_ms: Option<u64>) -> Result<serde_json::Value, EngineError>;
                fn navigate_frame(&self, frame_id: &str, url: &str, wait_until: Option<&str>, timeout_ms: Option<u64>) -> Result<String, EngineError>;
                fn navigate_frame_with_referer(&self, frame_id: &str, url: &str, referer: Option<&str>, wait_until: Option<&str>, timeout_ms: Option<u64>) -> Result<String, EngineError>;
                fn wait_for_frame_load_state(&self, frame_id: &str, state: &str, timeout_ms: Option<u64>) -> Result<(), EngineError>;
                fn eval_handle(&self, expression: &str, args: &[HandleArg], return_by_value: bool, await_promise: bool, frame_id: Option<&str>, timeout_ms: Option<u64>) -> Result<serde_json::Value, EngineError>;
                fn call_on_handle(&self, handle_id: &str, function_declaration: &str, args: &[HandleArg], return_by_value: bool, await_promise: bool, timeout_ms: Option<u64>) -> Result<serde_json::Value, EngineError>;
                fn get_handle_properties(&self, handle_id: &str) -> Result<Vec<HandlePropertyEntry>, EngineError>;
                fn release_handle(&self, handle_id: &str) -> Result<(), EngineError>;
                fn query_handle(&self, selector: &str, parent_handle_id: Option<&str>, frame_id: Option<&str>, locator: Option<&LocatorChain>) -> Result<Option<RemoteHandleDescriptor>, EngineError>;
                fn query_handles(&self, selector: &str, parent_handle_id: Option<&str>, frame_id: Option<&str>, locator: Option<&LocatorChain>) -> Result<Vec<RemoteHandleDescriptor>, EngineError>;
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos::IosSafariDriver;

#[cfg(not(target_os = "macos"))]
mod stub {
    use std::path::Path;
    use std::sync::Arc;

    use async_trait::async_trait;
    use playright_engine::{
        BrowserEngine, ContextOptions, EngineCapabilities, EngineContext, EngineError, EngineHealth,
    };
    use playright_protocol::EngineKind;

    use crate::ios_simulator::unsupported_on_non_macos;

    pub struct IosSafariDriver;

    impl IosSafariDriver {
        pub fn helper_pid(&self) -> Option<u32> {
            None
        }

        pub async fn launch(_runtime_dir: &Path) -> Result<Arc<Self>, EngineError> {
            Err(unsupported_on_non_macos())
        }
    }

    #[async_trait]
    impl BrowserEngine for IosSafariDriver {
        fn kind(&self) -> EngineKind {
            EngineKind::IosSafari
        }

        fn capabilities(&self) -> EngineCapabilities {
            EngineCapabilities {
                supports_backend_node_id: false,
                supports_freeze_lifecycle: false,
                supports_network_body: false,
                supports_network_interception: false,
            }
        }

        async fn health_check(&self) -> Result<EngineHealth, EngineError> {
            Ok(EngineHealth {
                alive: false,
                pid: None,
                tree_rss_bytes: 0,
                prewarmed_count: 0,
            })
        }

        async fn claim_context(
            &self,
            _opts: ContextOptions,
        ) -> Result<Box<dyn EngineContext>, EngineError> {
            Err(unsupported_on_non_macos())
        }

        async fn shutdown(&self) -> Result<(), EngineError> {
            Ok(())
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub use stub::IosSafariDriver;
