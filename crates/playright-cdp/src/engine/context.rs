use super::*;

pub struct ChromiumContext {
    pub(super) conn: Arc<CdpConnection>,
    pub(super) browser_context_id: String,
    pub(super) target_id: String,
    pub(super) cdp_session_id: String,
    pub(super) telemetry: Arc<Mutex<PageTelemetryState>>,
    pub(super) events_tx: broadcast::Sender<EngineRawEvent>,
    pub(super) page_dispatchers: TelemetryMap,
    pub(super) download_retry_notify: Arc<Notify>,
    pub(super) shutting_down: Arc<AtomicBool>,
    pub(super) viewport: Arc<Mutex<ViewportConfig>>,
    pub(super) owns_browser_context: bool,
    pub(super) is_default_context: bool,
    pub(super) is_external_attached: bool,
    pub(super) no_viewport: bool,
    pub(super) init_scripts: Arc<Mutex<Vec<String>>>,
    pub(super) extra_headers: Arc<Mutex<BTreeMap<String, String>>>,
    pub(super) known_targets: Arc<Mutex<HashSet<String>>>,
    pub(super) context_sessions: Arc<Mutex<HashSet<String>>>,
    pub(super) origin_seeds: OriginSeedMap,
    pub(super) target_create_lock: Arc<Mutex<()>>,
    pub(super) headless: bool,
    pub(super) binary_path: Arc<Path>,
    /// Permissions granted so far, by origin (`"*"` = every origin): a grant replaces what the
    /// browser holds for that origin, so each call re-sends the accumulated list, as Playwright does.
    pub(super) permissions: Arc<Mutex<BTreeMap<String, Vec<String>>>>,
    pub(super) ignore_https_errors: bool,
    pub(super) offline: Arc<AtomicBool>,
    pub(super) geolocation: Arc<Mutex<Option<GeolocationSpec>>>,
    pub(super) is_mobile: bool,
    pub(super) has_touch: bool,
    pub(super) user_agent: Option<String>,
    pub(super) http_credentials: Arc<Mutex<Option<HttpCredentialsSpec>>>,
    pub(super) proxy_credentials: Option<Arc<(String, String)>>,
    pub(super) proxy_spec: Option<Arc<ProxySpec>>,
    pub(super) javascript_enabled: bool,
    pub(super) bypass_csp: bool,
    pub(super) block_service_workers: bool,
    pub(super) emulation: Arc<Mutex<ContextEmulationState>>,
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
    pub(super) async fn all_context_and_oopif_sessions(&self) -> Vec<String> {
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

    pub(super) async fn apply_viewport(&self, vp: &ViewportConfig) -> Result<(), EngineError> {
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

    pub(super) async fn attach_existing_target(&self, target_id: String) -> Result<Box<dyn EngineContext>, EngineError> {
        Ok(Box::new(self.attach_existing_chromium_target(target_id).await?))
    }

    pub(super) async fn attach_existing_chromium_target(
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

        let cur_http_credentials = self.http_credentials.lock().await.clone();
        let emu = self.emulation.lock().await.clone();
        let effective_media = MediaEmulation {
            color_scheme: emu.color_scheme.clone(),
            ..MediaEmulation::default()
        };
        let effective_ua_override = match (&self.user_agent, &emu.locale, &emu.ua_override) {
            (Some(ua), Some(loc), _) => Some(json!({
                "userAgent": ua,
                "acceptLanguage": loc,
            })),
            (_, _, Some(ua_ovr)) => Some(ua_ovr.clone()),
            (Some(ua), None, None) => Some(json!({ "userAgent": ua })),
            (None, Some(loc), None) => self
                .conn
                .call(None, "Browser.getVersion", None)
                .await
                .ok()
                .and_then(|v| {
                    let ua = v["userAgent"].as_str().filter(|s| !s.is_empty())?;
                    let meta = derive_ua_metadata(
                        ua,
                        v["product"].as_str().unwrap_or_default(),
                        Some(self.binary_path.as_ref()),
                        host_os_version(),
                    );
                    Some(ua_override_params(ua, loc, meta))
                }),
            (None, None, None) => None,
        };
        let initial_fetch_params = compute_fetch_enable_params(
            &[],
            cur_http_credentials.as_ref(),
            self.proxy_credentials.is_some(),
        );
        let mut telemetry_state = PageTelemetryState::new();
        telemetry_state.origin_seeds = Some(Arc::clone(&self.origin_seeds));
        telemetry_state.init_main_frame(target_id.clone(), cdp_session_id.clone());
        telemetry_state.browser_context_id = self.browser_context_id.clone();
        telemetry_state.is_default_context = self.is_default_context;
        telemetry_state.http_credentials = cur_http_credentials.clone();
        telemetry_state.proxy_credentials = self.proxy_credentials.clone();
        telemetry_state.proxy_spec = self.proxy_spec.clone();
        telemetry_state.active_fetch_params = initial_fetch_params.clone();
        telemetry_state.context_init_scripts = Some(Arc::clone(&self.init_scripts));
        telemetry_state.context_extra_headers = Some(Arc::clone(&self.extra_headers));
        telemetry_state.context_offline = Some(Arc::clone(&self.offline));
        telemetry_state.context_geolocation = Some(Arc::clone(&self.geolocation));
        telemetry_state.has_touch = self.has_touch;
        telemetry_state.ignore_https_errors = self.ignore_https_errors;
        telemetry_state.user_agent = self.user_agent.clone();
        telemetry_state.worker_locale = emu.locale.clone();
        telemetry_state.worker_timezone = emu.timezone_id.clone();
        telemetry_state.worker_ua_override = effective_ua_override.clone();
        telemetry_state.media_emulation = effective_media.clone();
        telemetry_state.javascript_enabled = self.javascript_enabled;
        telemetry_state.bypass_csp = self.bypass_csp;
        telemetry_state.block_service_workers = self.block_service_workers;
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

        for domain in [
            "Page.enable",
            "Runtime.enable",
            "Network.enable",
            "DOM.enable",
            "Log.enable",
        ] {
            if let Err(err) = self.conn.call(Some(&cdp_session_id), domain, None).await {
                self.page_dispatchers.write().await.remove(&cdp_session_id);
                self.context_sessions.lock().await.remove(&cdp_session_id);
                self.conn.remove_session(&cdp_session_id);
                return Err(err);
            }
        }
        if let Err(err) =
            crate::isolated_world::register_target_bootstraps(&self.conn, &cdp_session_id).await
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
            cur_http_credentials.as_ref(),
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
        if let Some(ref loc) = emu.locale {
            let _ = self
                .conn
                .call(
                    Some(&cdp_session_id),
                    "Emulation.setLocaleOverride",
                    Some(json!({ "locale": loc })),
                )
                .await;
        }
        if let Some(ref ua_params) = effective_ua_override {
            let _ = self
                .conn
                .call(
                    Some(&cdp_session_id),
                    "Emulation.setUserAgentOverride",
                    Some(ua_params.clone()),
                )
                .await;
        }
        if let Some(ref tz) = emu.timezone_id {
            let _ = self
                .conn
                .call(
                    Some(&cdp_session_id),
                    "Emulation.setTimezoneOverride",
                    Some(json!({ "timezoneId": tz })),
                )
                .await;
        }
        if effective_media.is_active() {
            let _ = self
                .conn
                .call(
                    Some(&cdp_session_id),
                    "Emulation.setEmulatedMedia",
                    Some(effective_media.cdp_params()),
                )
                .await;
        }
        if let Some(ref fetch_params) = initial_fetch_params {
            let _ = self
                .conn
                .call(
                    Some(&cdp_session_id),
                    "Fetch.enable",
                    Some(fetch_params.clone()),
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
        if self.bypass_csp {
            let _ = self
                .conn
                .call(
                    Some(&cdp_session_id),
                    "Page.setBypassCSP",
                    Some(json!({ "enabled": true })),
                )
                .await;
        }
        if self.block_service_workers {
            let _ = self
                .conn
                .call(
                    Some(&cdp_session_id),
                    "Network.setBypassServiceWorker",
                    Some(json!({ "bypass": true })),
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
            is_default_context: self.is_default_context,
            is_external_attached: false,
            no_viewport: self.no_viewport,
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
            http_credentials: Arc::clone(&self.http_credentials),
            proxy_credentials: self.proxy_credentials.clone(),
            proxy_spec: self.proxy_spec.clone(),
            javascript_enabled: self.javascript_enabled,
            bypass_csp: self.bypass_csp,
            block_service_workers: self.block_service_workers,
            emulation: Arc::clone(&self.emulation),
        };
        if !self.no_viewport {
            let _ = child.apply_viewport(&vp).await;
        }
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
    pub(super) async fn settle_popup_initial_navigation(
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
            is_default_context: self.is_default_context,
            raw_sessions: Mutex::new(HashMap::new()),
            is_mobile: self.is_mobile,
            user_agent: self.user_agent.clone(),
            context_extra_headers: Arc::clone(&self.extra_headers),
            http_credentials: Arc::clone(&self.http_credentials),
            proxy_credentials: self.proxy_credentials.clone(),
            javascript_enabled: self.javascript_enabled,
            screencast_task: Mutex::new(None),
            handles: Mutex::new(CdpHandleRegistry::default()),
            context_emulation: Arc::clone(&self.emulation),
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

        let mut params = json!({
            "cookies": cdp_cookies,
        });
        maybe_insert_bctx(&mut params, &self.browser_context_id, self.is_default_context);
        self.conn
            .call(None, "Storage.setCookies", Some(params))
            .await?;
        Ok(())
    }

    async fn get_cookies(&self) -> Result<Vec<CookieRecord>, EngineError> {
        let mut params = json!({});
        maybe_insert_bctx(&mut params, &self.browser_context_id, self.is_default_context);
        let res = self
            .conn
            .call(None, "Storage.getCookies", Some(params))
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
        let cur_creds = self.http_credentials.lock().await.clone();

        let mut page_sids: Vec<String> = self.context_sessions.lock().await.iter().cloned().collect();
        if !page_sids.contains(&self.cdp_session_id) {
            page_sids.push(self.cdp_session_id.clone());
        }
        let mut seen_ptrs: HashSet<usize> = HashSet::new();
        let mut page_states: Vec<(String, Arc<Mutex<PageTelemetryState>>)> = Vec::new();
        {
            let disp = self.page_dispatchers.read().await;
            for sid in page_sids {
                if let Some(st) = disp.get(&sid) {
                    let ptr = Arc::as_ptr(st) as usize;
                    if seen_ptrs.insert(ptr) {
                        page_states.push((sid, Arc::clone(st)));
                    }
                }
            }
        }
        let self_ptr = Arc::as_ptr(&self.telemetry) as usize;
        if seen_ptrs.insert(self_ptr) {
            page_states.push((self.cdp_session_id.clone(), Arc::clone(&self.telemetry)));
        }

        for (fallback_sid, st_arc) in page_states {
            let (main_sid, oopif_sids, page_headers) = {
                let tel = st_arc.lock().await;
                let main_sid = if tel.main_cdp_session_id.is_empty() {
                    fallback_sid
                } else {
                    tel.main_cdp_session_id.clone()
                };
                let oopifs: Vec<String> = tel.oopif_sessions.keys().cloned().collect();
                (main_sid, oopifs, tel.page_extra_headers.clone())
            };
            let effective = merge_extra_headers(&headers, &page_headers, cur_creds.as_ref());
            for sid in std::iter::once(main_sid).chain(oopif_sids) {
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
        }
        Ok(())
    }

    async fn set_http_credentials(
        &self,
        http_credentials: Option<HttpCredentialsSpec>,
    ) -> Result<(), EngineError> {
        *self.http_credentials.lock().await = http_credentials.clone();
        let base_headers = self.extra_headers.lock().await.clone();

        // Update every live page's `Network.setExtraHTTPHeaders` (preserving per-page headers!),
        // `PageTelemetryState`, and `Fetch.enable`/`Fetch.disable` (keeping
        // `Fetch.enable { handleAuthRequests: true }` active iff proxy auth is still configured).
        let mut page_sids: Vec<String> = self.context_sessions.lock().await.iter().cloned().collect();
        if !page_sids.contains(&self.cdp_session_id) {
            page_sids.push(self.cdp_session_id.clone());
        }
        let mut seen_ptrs: HashSet<usize> = HashSet::new();
        let mut page_states: Vec<(String, Arc<Mutex<PageTelemetryState>>)> = Vec::new();
        {
            let disp = self.page_dispatchers.read().await;
            for sid in page_sids {
                if let Some(st) = disp.get(&sid) {
                    let ptr = Arc::as_ptr(st) as usize;
                    if seen_ptrs.insert(ptr) {
                        page_states.push((sid, Arc::clone(st)));
                    }
                }
            }
        }
        let self_ptr = Arc::as_ptr(&self.telemetry) as usize;
        if seen_ptrs.insert(self_ptr) {
            page_states.push((self.cdp_session_id.clone(), Arc::clone(&self.telemetry)));
        }

        for (fallback_sid, st_arc) in page_states {
            let (main_sid, oopif_sids, page_headers, next_fetch) = {
                let mut tel = st_arc.lock().await;
                tel.http_credentials = http_credentials.clone();
                tel.attempted_auth_requests
                    .retain(|k| k.starts_with("proxy:"));
                tel.attempted_auth_order
                    .retain(|k| k.starts_with("proxy:"));
                tel.pending_basic_auth_response_retry.clear();
                tel.pending_basic_auth_response_retry_order.clear();
                tel.auth_request_meta.clear();
                tel.auth_request_meta_order.clear();
                if http_credentials.is_none() {
                    tel.pending_auth_intercept_headers.clear();
                }
                let next_fetch = compute_fetch_enable_params(
                    &tel.user_route_patterns,
                    http_credentials.as_ref(),
                    tel.proxy_credentials.is_some(),
                );
                tel.active_fetch_params = next_fetch.clone();
                let main_sid = if tel.main_cdp_session_id.is_empty() {
                    fallback_sid
                } else {
                    tel.main_cdp_session_id.clone()
                };
                let oopifs: Vec<String> = tel.oopif_sessions.keys().cloned().collect();
                (main_sid, oopifs, tel.page_extra_headers.clone(), next_fetch)
            };

            let effective_headers =
                merge_extra_headers(&base_headers, &page_headers, http_credentials.as_ref());
            let target_sids: Vec<String> = std::iter::once(main_sid).chain(oopif_sids).collect();
            for sid in &target_sids {
                let res = self
                    .conn
                    .call(
                        Some(sid),
                        "Network.setExtraHTTPHeaders",
                        Some(json!({ "headers": &effective_headers })),
                    )
                    .await;
                if sid == &self.cdp_session_id {
                    res?;
                }
            }
            for sid in target_sids {
                let res = match &next_fetch {
                    Some(params) => {
                        self.conn
                            .call(Some(&sid), "Fetch.enable", Some(params.clone()))
                            .await
                            .map(|_| ())
                    }
                    None => self
                        .conn
                        .call(Some(&sid), "Fetch.disable", None)
                        .await
                        .map(|_| ()),
                };
                if sid == self.cdp_session_id {
                    res?;
                }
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
            "permissions": protocol,
        });
        maybe_insert_bctx(&mut params, &self.browser_context_id, self.is_default_context);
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
        let mut params = json!({});
        maybe_insert_bctx(&mut params, &self.browser_context_id, self.is_default_context);
        self.conn
            .call(None, "Browser.resetPermissions", Some(params))
            .await?;
        self.permissions.lock().await.clear();
        Ok(())
    }

    async fn clear_cookies(&self) -> Result<(), EngineError> {
        let mut params = json!({});
        maybe_insert_bctx(&mut params, &self.browser_context_id, self.is_default_context);
        self.conn
            .call(None, "Storage.clearCookies", Some(params))
            .await?;
        Ok(())
    }

    async fn delete_cookies(
        &self,
        cookies: Vec<playright_protocol::CookieDeleteSpec>,
    ) -> Result<(), EngineError> {
        for c in cookies {
            self.conn
                .call(
                    Some(&self.cdp_session_id),
                    "Network.deleteCookies",
                    Some(json!({
                        "name": c.name,
                        "domain": c.domain,
                        "path": c.path,
                    })),
                )
                .await?;
        }
        Ok(())
    }

    async fn new_page_context(&self) -> Result<Box<dyn EngineContext>, EngineError> {
        let _create_guard = self.target_create_lock.lock().await;
        let mut params = json!({
            "url": "about:blank",
        });
        maybe_insert_bctx(&mut params, &self.browser_context_id, self.is_default_context);
        let target_res = self
            .conn
            .call(None, "Target.createTarget", Some(params))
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
                let non_default_contexts: HashSet<String> = if self.is_default_context {
                    self.conn
                        .call_with_timeout(
                            None,
                            "Target.getBrowserContexts",
                            None,
                            Duration::from_secs(5),
                        )
                        .await
                        .ok()
                        .and_then(|v| {
                            v["browserContextIds"].as_array().map(|arr| {
                                arr.iter()
                                    .filter_map(|x| x.as_str().map(ToString::to_string))
                                    .collect()
                            })
                        })
                        .unwrap_or_default()
                } else {
                    HashSet::new()
                };
                if let Some(list) = res["targetInfos"].as_array() {
                    let mut known = self.known_targets.lock().await;
                    let mut opener_match: Option<(String, String)> = None;
                    let mut ctx_match: Option<(String, String)> = None;
                    for info in list {
                        let ttype = info["type"].as_str().unwrap_or("");
                        let bctx = info["browserContextId"].as_str().unwrap_or("");
                        let tid = info["targetId"].as_str().unwrap_or("");
                        let turl = info["url"].as_str().unwrap_or("");
                        let matches_ctx = if self.is_default_context {
                            bctx.is_empty()
                                || (!self.browser_context_id.is_empty()
                                    && bctx == self.browser_context_id)
                                || !non_default_contexts.contains(bctx)
                        } else {
                            bctx == self.browser_context_id
                        };
                        if ttype == "page"
                            && matches_ctx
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
        let (pending_dialog_sids, oopif_sids, worker_sids) = {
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
            let mut w_sids: Vec<String> = guard
                .workers
                .drain(..)
                .map(|w| w.worker_id)
                .collect();
            w_sids.extend(guard.service_worker_sessions.drain().map(|(_, s)| s));
            let dlg_sids: Vec<String> = guard.pending_dialogs.drain(..).map(|(_, s)| s).collect();
            let oopifs: Vec<String> = guard.oopif_sessions.drain().map(|(s, _)| s).collect();
            (dlg_sids, oopifs, w_sids)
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
            for sid in oopif_sids.iter().chain(worker_sids.iter()) {
                disp.remove(sid);
            }
        }
        self.conn.remove_session(&self.cdp_session_id);
        for sid in oopif_sids.iter().chain(worker_sids.iter()) {
            self.conn.remove_session(sid);
        }
        if self.is_external_attached && self.shutting_down.load(Ordering::Acquire) {
            let _ = self
                .conn
                .call_with_timeout(
                    None,
                    "Target.detachFromTarget",
                    Some(json!({ "sessionId": self.cdp_session_id })),
                    dispose_timeout,
                )
                .await;
        } else {
            let _ = self
                .conn
                .call_with_timeout(
                    None,
                    "Target.closeTarget",
                    Some(json!({ "targetId": self.target_id })),
                    dispose_timeout,
                )
                .await;
        }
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

