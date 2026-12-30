use base64::Engine as _;

use super::*;

/// Reads the per-session CDP stream: the transport queues an event before it resolves any later
/// reply, so after the epilogue round-trip every navigation the action requested is already here.
struct CdpNavigationSignals<'a> {
    pub(super) page: &'a ChromiumPage,
    pub(super) rx: mpsc::UnboundedReceiver<CdpEvent>,
}

/// Follows one input action's navigation through the raw CDP events of its page (`session`,
/// whose main frame has the target's id, `main`).
struct MainFrameNavigation<'a> {
    pub(super) session: &'a str,
    pub(super) main: &'a str,
    /// The frame started loading after the latest request: its `frameStoppedLoading` now ends
    /// that navigation (and not a load that was already running before it).
    pub(super) started: bool,
    /// Id of the latest main-frame document request: its failure aborts the navigation (as
    /// Playwright's, for the frame's pending document; an earlier one was replaced).
    pub(super) document: Option<String>,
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
    pub(super) page: &'a ChromiumPage,
    pub(super) rx: mpsc::UnboundedReceiver<CdpEvent>,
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
    pub(super) conn: Arc<CdpConnection>,
    pub(super) target_id: String,
    pub(super) cdp_session_id: String,
    pub(super) telemetry: Arc<Mutex<PageTelemetryState>>,
    pub(super) events_tx: broadcast::Sender<EngineRawEvent>,
    pub(super) viewport: Arc<Mutex<ViewportConfig>>,
    #[allow(dead_code)]
    pub(super) headless: bool,
    pub(super) binary_path: Arc<Path>,
    /// Pointer position and held buttons, shared by `mouse.move/down/up` and every action that
    /// moves the pointer (as Playwright's `Mouse` does).
    pub(super) mouse: std::sync::Mutex<MouseState>,
    pub(super) browser_context_id: String,
    pub(super) is_default_context: bool,
    /// Raw sessions a test attached to this page (`browserContext.newCDPSession`), by id.
    pub(super) raw_sessions: Mutex<HashMap<String, Arc<RawCdpSession>>>,
    pub(super) is_mobile: bool,
    pub(super) user_agent: Option<String>,
    pub(super) context_extra_headers: Arc<Mutex<BTreeMap<String, String>>>,
    pub(super) http_credentials: Arc<Mutex<Option<HttpCredentialsSpec>>>,
    pub(super) proxy_credentials: Option<Arc<(String, String)>>,
    pub(super) javascript_enabled: bool,
    pub(super) screencast_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Tracked CDP remote object handles (`objectId` -> owning session/frame), bounded to `MAX_TRACKED_HANDLES`.
    pub(super) handles: Mutex<CdpHandleRegistry>,
    pub(super) context_emulation: Arc<Mutex<ContextEmulationState>>,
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
pub(super) struct MouseState {
    pub(super) x: f64,
    pub(super) y: f64,
    pub(super) buttons: u8,
    /// Modifier keys held, by `keyboard.down()` or `set_modifiers` (CDP bits): the one source
    /// for keyboard and mouse events.
    pub(super) modifiers: u32,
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

/// Best-effort focus emulation + active lifecycle for a freshly attached page session, so
/// `requestAnimationFrame` keeps ticking when several targets share one headless browser.
/// Also enables `Target.setAutoAttach` for dedicated WebWorkers so `page.workers()` sees them.
pub(super) async fn prime_target_activity(conn: &Arc<CdpConnection>, cdp_session_id: &str) {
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

pub(super) fn is_cdp_call_timeout(err: &EngineError) -> bool {
    matches!(err, EngineError::Internal(msg) if msg.starts_with("CDP call timed out"))
}

impl ChromiumPage {
    /// A raw session this page attached; any other id (the daemon's own session included) is
    /// refused.
    pub(super) async fn raw_session(&self, id: &str) -> Result<Arc<RawCdpSession>, EngineError> {
        self.raw_sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| raw_cdp_session_detached(None))
    }

    pub(super) async fn compute_css_selector_for_backend_node_in_session(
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

    /// Returns `true` when `err` indicates this page's CDP target session detached while the
    /// underlying Chromium browser process connection is still alive (e.g. a popup calling
    /// `window.close()` inside a click handler). Never matches a full Chromium crash or a
    /// renderer target crash (`Inspector.targetCrashed`).
    pub(super) fn is_target_session_detached(&self, err: &EngineError) -> bool {
        if !self.conn.is_alive() {
            return false;
        }
        match err {
            EngineError::Disconnected(msg) => {
                msg.contains(crate::transport::CDP_TARGET_DETACHED_REASON)
            }
            EngineError::Internal(msg) => {
                msg.contains("-32001") || msg.contains("Session with given id not found")
            }
            EngineError::Coded { message, .. } => {
                message.contains("-32001") || message.contains("Session with given id not found")
            }
        }
    }

    /// Time one CDP round-trip may take given the action deadline: never below 250ms (a call
    /// must be able to complete at all), never above 5s.
    pub(super) fn call_budget(deadline: tokio::time::Instant) -> Duration {
        deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .clamp(Duration::from_millis(250), Duration::from_millis(5000))
    }

    /// Re-enables per-session focus emulation (best-effort) without calling `Page.bringToFront`,
    /// so parallel workers sharing one headless browser retain independent `document.hasFocus()`
    /// and `:focus-within` without stealing active focus from sibling tabs.
    pub(super) async fn ensure_focus_emulation(&self) {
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

    pub(super) async fn eval_json_with_timeout(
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

    pub(super) fn is_nav_interrupted(err: &EngineError) -> bool {
        let msg = err.to_string();
        msg.contains("Execution context was destroyed")
            || msg.contains("Cannot find context")
            || msg.contains("Inspected target navigated or closed")
    }

    pub(super) async fn eval_with_nav_retry(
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
    pub(super) async fn wait_load_event(&self, timeout_ms: u64) -> Result<(), EngineError> {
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

    pub(super) async fn release_object(&self, obj_id: &str) {
        self.conn.send_fire_and_forget(
            Some(&self.cdp_session_id),
            "Runtime.releaseObject",
            Some(json!({ "objectId": obj_id })),
        );
    }

    /// After a history move or a reload: waits for the new document (then for it to be
    /// interactive). `raw_rx` was subscribed before the move. Gives up looking for a commit after
    /// 2 s unless the main frame is loading a document meanwhile: a slow server then gets the
    /// whole timeout, and the old document is never taken for the new one.
    ///
    /// Returns `Ok(true)` if a real cross-document HTTP navigation committed, or `Ok(false)` for
    /// same-document (`#hash`/`pushState`) moves, BFCache restores, non-HTTP documents, or
    /// cancelled/204 navigations.
    pub(super) async fn wait_nav_transition(
        &self,
        prev_url: Option<&str>,
        marker_id: u64,
        mut ev_rx: broadcast::Receiver<EngineRawEvent>,
        mut raw_rx: mpsc::UnboundedReceiver<CdpEvent>,
        timeout_ms: u64,
    ) -> Result<bool, EngineError> {
        enum RawOutcome {
            Continue,
            CrossDocCommitted(bool),
            SameDocCommitted,
            Ended,
        }
        let is_http = |u: &str| u.starts_with("http://") || u.starts_with("https://");
        let start = tokio::time::Instant::now();
        let commit_deadline = start + Duration::from_millis(timeout_ms.min(2000));
        let deadline = start + Duration::from_millis(timeout_ms);
        let mut nav = MainFrameNavigation {
            session: &self.cdp_session_id,
            main: &self.target_id,
            started: false,
            document: None,
        };
        let mut saw_http_doc_response = false;
        let mut saw_bfcache_restore = false;
        let marker_check_js = format!("window.__pr_nav_marker === {marker_id}");
        let mut classify_raw = |nav: &mut MainFrameNavigation<'_>, ev: &CdpEvent| -> RawOutcome {
            if ev.session_id.as_deref() == Some(self.cdp_session_id.as_str()) {
                let p = &ev.params;
                let on_main = p["frameId"].as_str() == Some(self.target_id.as_str());
                match ev.method.as_str() {
                    "Network.responseReceived"
                        if on_main && p["type"].as_str() == Some("Document") =>
                    {
                        if p["response"]["url"].as_str().is_some_and(is_http) {
                            saw_http_doc_response = true;
                        }
                        return RawOutcome::Continue;
                    }
                    "Page.navigatedWithinDocument" if on_main => {
                        return RawOutcome::SameDocCommitted;
                    }
                    "Page.frameNavigated" if p["frame"]["parentId"].is_null() => {
                        if p["type"].as_str() == Some("BackForwardCacheRestore") {
                            saw_bfcache_restore = true;
                            return RawOutcome::CrossDocCommitted(false);
                        }
                        let url = p["frame"]["url"].as_str().unwrap_or_default();
                        return RawOutcome::CrossDocCommitted(saw_http_doc_response || is_http(url));
                    }
                    _ => {}
                }
            }
            match nav.signal(ev) {
                Some(NavigationSignal::Committed(url)) => {
                    RawOutcome::CrossDocCommitted(saw_http_doc_response || is_http(&url))
                }
                // No new document after all (a 204, a cancelled load): the page stays.
                Some(NavigationSignal::Ended) => RawOutcome::Ended,
                _ => RawOutcome::Continue,
            }
        };
        let mut pending_raw: Option<CdpEvent> = None;
        loop {
            if let Some(ev) = pending_raw.take() {
                match classify_raw(&mut nav, &ev) {
                    RawOutcome::CrossDocCommitted(http_nav) => {
                        let elapsed = start.elapsed().as_millis() as u64;
                        let rem = timeout_ms.saturating_sub(elapsed).max(200);
                        self.wait_load_event(rem).await?;
                        return Ok(http_nav);
                    }
                    RawOutcome::SameDocCommitted | RawOutcome::Ended => return Ok(false),
                    RawOutcome::Continue => {}
                }
            }
            while let Ok(ev) = raw_rx.try_recv() {
                match classify_raw(&mut nav, &ev) {
                    RawOutcome::CrossDocCommitted(http_nav) => {
                        let elapsed = start.elapsed().as_millis() as u64;
                        let rem = timeout_ms.saturating_sub(elapsed).max(200);
                        self.wait_load_event(rem).await?;
                        return Ok(http_nav);
                    }
                    RawOutcome::SameDocCommitted | RawOutcome::Ended => return Ok(false),
                    RawOutcome::Continue => {}
                }
            }
            while let Ok(ev) = ev_rx.try_recv() {
                if let EngineRawEvent::FrameNavigated { url } = ev {
                    while let Ok(raw_ev) = raw_rx.try_recv() {
                        match classify_raw(&mut nav, &raw_ev) {
                            RawOutcome::CrossDocCommitted(http_nav) => {
                                let elapsed = start.elapsed().as_millis() as u64;
                                let rem = timeout_ms.saturating_sub(elapsed).max(200);
                                self.wait_load_event(rem).await?;
                                return Ok(http_nav);
                            }
                            RawOutcome::SameDocCommitted | RawOutcome::Ended => return Ok(false),
                            RawOutcome::Continue => {}
                        }
                    }
                    let elapsed = start.elapsed().as_millis() as u64;
                    let rem = timeout_ms.saturating_sub(elapsed).max(200);
                    self.wait_load_event(rem).await?;
                    return Ok(!saw_bfcache_restore && (saw_http_doc_response || is_http(&url)));
                }
            }
            let marker_alive = self
                .eval_internal_json(&marker_check_js, false)
                .await
                .ok()
                .and_then(|v| v.as_bool());
            if marker_alive == Some(false) {
                while let Ok(raw_ev) = raw_rx.try_recv() {
                    match classify_raw(&mut nav, &raw_ev) {
                        RawOutcome::CrossDocCommitted(http_nav) => {
                            let elapsed = start.elapsed().as_millis() as u64;
                            let rem = timeout_ms.saturating_sub(elapsed).max(200);
                            self.wait_load_event(rem).await?;
                            return Ok(http_nav);
                        }
                        RawOutcome::SameDocCommitted | RawOutcome::Ended => return Ok(false),
                        RawOutcome::Continue => {}
                    }
                }
                let elapsed = start.elapsed().as_millis() as u64;
                let rem = timeout_ms.saturating_sub(elapsed).max(200);
                self.wait_load_event(rem).await?;
                let cur_http = self
                    .current_url()
                    .await
                    .map(|u| is_http(&u))
                    .unwrap_or(false);
                return Ok(!saw_bfcache_restore && (saw_http_doc_response || cur_http));
            }
            if let Some(prev) = prev_url {
                if let Ok(now) = self.current_url().await {
                    if now != prev {
                        while let Ok(raw_ev) = raw_rx.try_recv() {
                            match classify_raw(&mut nav, &raw_ev) {
                                RawOutcome::CrossDocCommitted(http_nav) => {
                                    let elapsed = start.elapsed().as_millis() as u64;
                                    let rem = timeout_ms.saturating_sub(elapsed).max(200);
                                    self.wait_load_event(rem).await?;
                                    return Ok(http_nav);
                                }
                                RawOutcome::SameDocCommitted | RawOutcome::Ended => return Ok(false),
                                RawOutcome::Continue => {}
                            }
                        }
                        if marker_alive == Some(true) {
                            // URL changed within the same JS document (`#hash` / `pushState`).
                            return Ok(false);
                        }
                        let elapsed = start.elapsed().as_millis() as u64;
                        let rem = timeout_ms.saturating_sub(elapsed).max(200);
                        self.wait_load_event(rem).await?;
                        return Ok(!saw_bfcache_restore && (saw_http_doc_response || is_http(&now)));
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
                    if let Ok(EngineRawEvent::FrameNavigated { url }) = maybe_ev {
                        while let Ok(raw_ev) = raw_rx.try_recv() {
                            match classify_raw(&mut nav, &raw_ev) {
                                RawOutcome::CrossDocCommitted(http_nav) => {
                                    let elapsed = start.elapsed().as_millis() as u64;
                                    let rem = timeout_ms.saturating_sub(elapsed).max(200);
                                    self.wait_load_event(rem).await?;
                                    return Ok(http_nav);
                                }
                                RawOutcome::SameDocCommitted | RawOutcome::Ended => return Ok(false),
                                RawOutcome::Continue => {}
                            }
                        }
                        let elapsed = start.elapsed().as_millis() as u64;
                        let rem = timeout_ms.saturating_sub(elapsed).max(200);
                        self.wait_load_event(rem).await?;
                        return Ok(!saw_bfcache_restore && (saw_http_doc_response || is_http(&url)));
                    }
                }
                _ = tokio::time::sleep(step) => {}
            }
        }
        let elapsed = start.elapsed().as_millis() as u64;
        let rem = timeout_ms.saturating_sub(elapsed).max(200);
        self.wait_load_event(rem).await?;
        Ok(false)
    }

    pub(super) async fn resolve_node_object_id(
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

    pub(super) async fn eval_internal_json_with_timeout(
        &self,
        script: &str,
        await_promise: bool,
        timeout_ms: u64,
    ) -> Result<Value, EngineError> {
        crate::isolated_world::eval_in_playright_world(
            &self.conn,
            &self.telemetry,
            &self.cdp_session_id,
            &self.target_id,
            script,
            await_promise,
            timeout_ms,
        )
        .await
    }

    pub(super) async fn eval_internal_with_nav_retry(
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
            match self
                .eval_internal_json_with_timeout(&script, true, script_budget)
                .await
            {
                Ok(v) => return Ok(v),
                Err(err) if Self::is_nav_interrupted(&err) => {
                    let now = tokio::time::Instant::now();
                    if now < deadline
                        || (timeout_ms == 0 && !zero_retried && now < zero_retry_deadline)
                    {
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

    pub(super) async fn resolve_node_object_id_within(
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
        let fallback_expr =
            if fallback_css.is_none() && role_name.is_none() && text_query.is_none() {
                Some("(window.__prAmbiguousTarget = 0, window.__pr_loc_target || null)".to_string())
            } else if backend_node_id.is_some() {
                // The ref's own DOM node is gone (the document was rebuilt or the node was replaced):
                // refuse positional CSS fallbacks and apply bound identity recovery.
                playright_engine::dom_js::rebound_role_for_lost_node(
                    role_name,
                    fallback_css,
                    text_query,
                )
                .map(|rebound_role| {
                    let role_pair = rebound_role.as_ref().map(|(r, n)| (r.as_str(), n.as_str()));
                    build_resolve_selector_stub_js(fallback_css, role_pair, text_query)
                })
            } else {
                Some(build_resolve_selector_stub_js(fallback_css, role_name, text_query))
            };
        crate::isolated_world::resolve_node_in_playright_world(
            &self.conn,
            &self.telemetry,
            &self.cdp_session_id,
            &self.target_id,
            backend_node_id,
            fallback_expr.as_deref(),
            budget,
        )
        .await
    }
}

#[async_trait]
impl EnginePage for ChromiumPage {
    fn page_id(&self) -> &str {
        &self.target_id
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
        self.release_all_handles().await;
        let rpc_timeout = Duration::from_millis(timeout_ms)
            .saturating_add(Duration::from_secs(5))
            .max(Duration::from_secs(30));
        let mut params = json!({ "url": url });
        if let Some(r) = referer.filter(|s| !s.is_empty()) {
            params["referrer"] = json!(r);
            params["referrerPolicy"] = json!("unsafeUrl");
        }
        let (prev_loader_id, prev_url) = {
            let guard = self.telemetry.lock().await;
            guard
                .frame_tree
                .get(&self.target_id)
                .map(|f| (f.loader_id.clone(), f.url.clone()))
                .unwrap_or((None, String::new()))
        };
        let mut nav_rx = self.conn.subscribe_session(&self.cdp_session_id);
        let nav_deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let res = tokio::time::timeout(
            Duration::from_millis(timeout_ms),
            self.conn.call_with_timeout(
                Some(&self.cdp_session_id),
                "Page.navigate",
                Some(params),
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

        // Wait for the new document to commit (matching `loaderId` or URL change) before polling
        // `document.readyState`, so we do not return early on the outgoing `about:blank` document's
        // "complete" state (especially on non-prewarmed or WebSocket-attached CDP targets).
        // Also exit promptly on `Page.frameStoppedLoading` (e.g. HTTP 204 No Content).
        let expected_loader = res["loaderId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        if expected_loader.is_some() && expected_loader != prev_loader_id {
            let mut saw_started_loading = false;
            loop {
                let committed = {
                    let guard = self.telemetry.lock().await;
                    guard.frame_tree.get(&self.target_id).is_some_and(|f| {
                        f.loader_id == expected_loader
                            || (f.loader_id.is_some() && f.loader_id != prev_loader_id)
                            || (!f.url.is_empty() && f.url != prev_url)
                    })
                };
                if committed {
                    break;
                }
                let now = tokio::time::Instant::now();
                if now >= nav_deadline {
                    return Err(EngineError::coded(
                        ErrorCode::NavigationTimeout,
                        format!("navigation to {url} timed out after {timeout_ms}ms"),
                        true,
                    ));
                }
                let step = (nav_deadline - now).min(Duration::from_millis(25));
                match tokio::time::timeout(step, nav_rx.recv()).await {
                    Ok(None) => {
                        return Err(EngineError::Disconnected(
                            "CDP session disconnected during navigation".to_string(),
                        ));
                    }
                    Ok(Some(ev)) => {
                        if (ev.method == "Target.detachedFromTarget"
                            && ev.params["sessionId"].as_str() == Some(self.cdp_session_id.as_str()))
                            || matches!(
                                ev.method.as_str(),
                                "Inspector.detached" | "Inspector.targetCrashed"
                            )
                        {
                            return Err(EngineError::Disconnected(format!(
                                "CDP session disconnected during navigation ({})",
                                ev.method
                            )));
                        }
                        if ev.method == "Page.frameStartedLoading"
                            && ev.params["frameId"].as_str() == Some(&self.target_id)
                        {
                            saw_started_loading = true;
                        } else if (ev.method == "Page.frameStoppedLoading"
                            && ev.params["frameId"].as_str() == Some(&self.target_id)
                            && saw_started_loading)
                            || (ev.method == "Page.frameNavigated"
                                && ev.params["frame"]["id"].as_str() == Some(&self.target_id)
                                && ev.params["frame"]["loaderId"].as_str()
                                    == expected_loader.as_deref())
                        {
                            break;
                        }
                    }
                    Err(_) => {}
                }
            }
        }
        drop(nav_rx);

        let remaining_ms = nav_deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .as_millis() as u64;
        self.wait_load_event(remaining_ms.max(100)).await?;
        let (final_url_res, title_res) = tokio::join!(self.current_url(), self.current_title());
        let final_url = final_url_res.unwrap_or_else(|_| url.to_string());
        let title = title_res.unwrap_or_default();
        Ok(NavigationOutcome { final_url, title })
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
                self.eval_json_with_timeout(&script, true, limit_ms).await
            },
            || async { self.eval_json("document.readyState", false).await },
        )
        .await
    }

    async fn go_back(&self, timeout_ms: u64) -> Result<bool, EngineError> {
        static NAV_MARKER_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let hist = self
            .conn
            .call(Some(&self.cdp_session_id), "Page.getNavigationHistory", None)
            .await?;
        let idx = hist["currentIndex"].as_u64().unwrap_or(0) as usize;
        if idx == 0 {
            return Ok(false);
        }
        let entry_id = hist["entries"]
            .as_array()
            .and_then(|arr| arr.get(idx - 1))
            .and_then(|e| e["id"].as_i64());
        let prev_url = self.current_url().await.ok();
        let marker_id = NAV_MARKER_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _ = self
            .eval_internal_json(&format!("window.__pr_nav_marker = {marker_id}"), false)
            .await;
        let ev_rx = self.telemetry.lock().await.events_tx.subscribe();
        let raw_rx = self.conn.subscribe_session(&self.cdp_session_id);
        if let Some(eid) = entry_id {
            self.conn
                .call(
                    Some(&self.cdp_session_id),
                    "Page.navigateToHistoryEntry",
                    Some(json!({ "entryId": eid })),
                )
                .await?;
        } else {
            self.eval_json("history.back()", false).await?;
        }
        self.release_all_handles().await;
        self.wait_nav_transition(prev_url.as_deref(), marker_id, ev_rx, raw_rx, timeout_ms)
            .await
    }

    async fn go_forward(&self, timeout_ms: u64) -> Result<bool, EngineError> {
        static NAV_MARKER_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let hist = self
            .conn
            .call(Some(&self.cdp_session_id), "Page.getNavigationHistory", None)
            .await?;
        let idx = hist["currentIndex"].as_u64().unwrap_or(0) as usize;
        let entries = hist["entries"].as_array();
        let count = entries.map(|a| a.len()).unwrap_or(0);
        if idx + 1 >= count {
            return Ok(false);
        }
        let entry_id = entries
            .and_then(|arr| arr.get(idx + 1))
            .and_then(|e| e["id"].as_i64());
        let prev_url = self.current_url().await.ok();
        let marker_id = NAV_MARKER_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _ = self
            .eval_internal_json(&format!("window.__pr_nav_marker = {marker_id}"), false)
            .await;
        let ev_rx = self.telemetry.lock().await.events_tx.subscribe();
        let raw_rx = self.conn.subscribe_session(&self.cdp_session_id);
        if let Some(eid) = entry_id {
            self.conn
                .call(
                    Some(&self.cdp_session_id),
                    "Page.navigateToHistoryEntry",
                    Some(json!({ "entryId": eid })),
                )
                .await?;
        } else {
            self.eval_json("history.forward()", false).await?;
        }
        self.release_all_handles().await;
        self.wait_nav_transition(prev_url.as_deref(), marker_id, ev_rx, raw_rx, timeout_ms)
            .await
    }

    async fn reload(&self, timeout_ms: u64) -> Result<(), EngineError> {
        static NAV_MARKER_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        self.release_all_handles().await;
        let marker_id = NAV_MARKER_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _ = self
            .eval_internal_json(&format!("window.__pr_nav_marker = {marker_id}"), false)
            .await;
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
        let _ = self
            .wait_nav_transition(None, marker_id, ev_rx, raw_rx, timeout_ms)
            .await?;
        Ok(())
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

    async fn set_extra_headers(&self, headers: BTreeMap<String, String>) -> Result<(), EngineError> {
        let ctx_headers = self.context_extra_headers.lock().await.clone();
        let cur_creds = self.http_credentials.lock().await.clone();
        let oopif_sids = {
            let mut guard = self.telemetry.lock().await;
            guard.page_extra_headers = headers.clone();
            guard.oopif_sessions.keys().cloned().collect::<Vec<_>>()
        };
        let effective = merge_extra_headers(&ctx_headers, &headers, cur_creds.as_ref());
        self.conn
            .call(
                Some(&self.cdp_session_id),
                "Network.setExtraHTTPHeaders",
                Some(json!({ "headers": &effective })),
            )
            .await?;
        for osid in oopif_sids {
            let _ = self
                .conn
                .call(
                    Some(&osid),
                    "Network.setExtraHTTPHeaders",
                    Some(json!({ "headers": &effective })),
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

    async fn eval_internal_json(
        &self,
        script: &str,
        await_promise: bool,
    ) -> Result<Value, EngineError> {
        self.eval_internal_json_with_timeout(script, await_promise, 25_000)
            .await
    }

    async fn extract_interactive(
        &self,
        full_page: bool,
        max_badges: usize,
    ) -> Result<Vec<InteractiveElementRaw>, EngineError> {
        let expr = build_extract_interactive_stub_js(full_page, max_badges, false);
        let val = self.eval_internal_json(&expr, false).await?;
        let mut elements: Vec<InteractiveElementRaw> = serde_json::from_value(val)
            .map_err(|e| EngineError::Internal(format!("failed to decode interactive refs: {e}")))?;

        crate::isolated_world::bind_last_nodes_backend_ids(
            &self.conn,
            &self.telemetry,
            &self.cdp_session_id,
            &self.target_id,
            PLAYRIGHT_INTERACTIVE_OBJECT_GROUP,
            &mut elements,
        )
        .await;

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
                let mut res = self
                    .conn
                    .call_with_timeout(
                        Some(&self.cdp_session_id),
                        "Runtime.callFunctionOn",
                        Some(json!({
                            "objectId": obj_id,
                            "functionDeclaration": CHECK_ACTIONABILITY_STUB_FN_JS,
                            "arguments": [{ "value": force }, { "value": lenient }, { "value": !self.javascript_enabled }],
                            "awaitPromise": true,
                            "returnByValue": true,
                        })),
                        Self::call_budget(deadline),
                    )
                    .await;
                if let Ok(ref r) = res {
                    if r["result"]["value"].as_str() == Some(LOCATOR_RUNTIME_SENTINEL) {
                        res = self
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
                    }
                }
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
                    .eval_internal_json_with_timeout(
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
        let mut params = json!({ "guid": download_id });
        maybe_insert_bctx(&mut params, &self.browser_context_id, self.is_default_context);
        self.conn
            .call(None, "Browser.cancelDownload", Some(params))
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
        self.mouse_click_with_delay(x, y, button, click_count, 0).await
    }

    async fn mouse_click_with_delay(
        &self,
        x: f64,
        y: f64,
        button: MouseButton,
        click_count: u8,
        delay_ms: u64,
    ) -> Result<(), EngineError> {
        let delay_ms = delay_ms.min(playright_engine::MAX_CLICK_DELAY_MS);
        let btn = match button {
            MouseButton::Left => "left",
            MouseButton::Right => "right",
            MouseButton::Middle => "middle",
        };
        self.mouse_move(x, y).await?;
        let modifiers = self.mouse.lock().unwrap().modifiers;
        for count in 1..=click_count.max(1) {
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
            if delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            let up_res = self
                .conn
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
                .await;
            match up_res {
                Ok(_) => {}
                Err(err) if self.is_target_session_detached(&err) => return Ok(()),
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    async fn mouse_click_with_delay_deadline(
        &self,
        x: f64,
        y: f64,
        button: MouseButton,
        click_count: u8,
        delay_ms: u64,
        deadline: tokio::time::Instant,
    ) -> Result<(), EngineError> {
        let delay_ms = delay_ms.min(playright_engine::MAX_CLICK_DELAY_MS);
        let btn = match button {
            MouseButton::Left => "left",
            MouseButton::Right => "right",
            MouseButton::Middle => "middle",
        };
        self.mouse_move(x, y).await?;
        let modifiers = self.mouse.lock().unwrap().modifiers;
        for count in 1..=click_count.max(1) {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(EngineError::coded(
                    ErrorCode::SettleTimeout,
                    format!("click timed out before press {count}"),
                    true,
                ));
            }
            self.conn
                .call_with_timeout(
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
                    Self::call_budget(deadline),
                )
                .await?;
            let timed_out = if delay_ms > 0 {
                let hold_end = now + Duration::from_millis(delay_ms);
                if hold_end > deadline {
                    tokio::time::sleep_until(deadline).await;
                    true
                } else {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    false
                }
            } else {
                false
            };
            let up_res = self
                .conn
                .call_with_timeout(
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
                    Self::call_budget(deadline),
                )
                .await;
            if timed_out {
                return Err(EngineError::coded(
                    ErrorCode::SettleTimeout,
                    format!("click timed out during {delay_ms}ms hold"),
                    true,
                ));
            }
            match up_res {
                Ok(_) => {}
                Err(err) if self.is_target_session_detached(&err) => return Ok(()),
                Err(err) => return Err(err),
            }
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
        self.fill_target_with_force(x, y, backend_node_id, fallback_css, value, clear, false)
            .await
    }

    async fn fill_target_with_force(
        &self,
        x: f64,
        y: f64,
        backend_node_id: Option<i64>,
        fallback_css: Option<&str>,
        value: &str,
        clear: bool,
        force: bool,
    ) -> Result<(), EngineError> {
        const VERIFY_SETTLED_FN: &str = r#"function(expected) {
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
        }"#;

        if !force {
            self.mouse_click(x, y, MouseButton::Left, 1).await?;
        }

        // Resolve the DOM element once and reuse `obj_id` across `Input.insertText` to cut
        // redundant `DOM.resolveNode` + `Runtime.releaseObject` round-trips.
        let resolved = self
            .resolve_node_object_id(backend_node_id, fallback_css, None, None)
            .await?;

        if let Some((ref obj_id, _)) = resolved {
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
        }

        if !value.is_empty() {
            let insert_res = self
                .conn
                .call(
                    Some(&self.cdp_session_id),
                    "Input.insertText",
                    Some(json!({ "text": value })),
                )
                .await;
            if let Err(err) = insert_res {
                if let Some((ref obj_id, _)) = resolved {
                    self.release_object(obj_id).await;
                }
                return Err(err);
            }
        }

        // Verify value settled on input/textarea (fallback to native descriptor for special inputs).
        // Reuse the already-resolved `obj_id`; only re-resolve if `insertText` invalidated it.
        let mut verified = false;
        if let Some((ref obj_id, _)) = resolved {
            verified = self
                .conn
                .call(
                    Some(&self.cdp_session_id),
                    "Runtime.callFunctionOn",
                    Some(json!({
                        "objectId": obj_id,
                        "functionDeclaration": VERIFY_SETTLED_FN,
                        "arguments": [{ "value": value }],
                    })),
                )
                .await
                .is_ok();
            self.release_object(obj_id).await;
        }
        if !verified {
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
                            "functionDeclaration": VERIFY_SETTLED_FN,
                            "arguments": [{ "value": value }],
                        })),
                    )
                    .await;
                self.release_object(&obj_id).await;
            }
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

    async fn capture_frame_webp(
        &self,
        opts: CaptureOptions,
        quality: u8,
    ) -> Result<Option<(Vec<u8>, u32, u32)>, EngineError> {
        let vp = self.viewport.lock().await.clone();
        let mut params = json!({
            "format": "webp",
            "quality": quality.clamp(1, 100),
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
        let (width, height) = parse_webp_dimensions(&bytes).unwrap_or((vp.width, vp.height));
        Ok(Some((bytes, width, height)))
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
        let (width, height) = parse_png_dimensions(&bytes).unwrap_or((css_width, css_height));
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

    async fn wait_for_raf(&self, count: u8) -> Result<(), EngineError> {
        engine_shared::wait_for_raf_via_page(self, self.javascript_enabled, count).await
    }

    async fn settle_probe(
        &self,
        ignore_patterns: &[String],
    ) -> Result<SettleStateSnapshot, EngineError> {
        let globset = SETTLE_GLOB_CACHE.get_or_build(ignore_patterns, build_ignore_globset);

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
            .eval_internal_json(playright_engine::dom_js::SETTLE_PROBE_JS, false)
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
            self.context_emulation.lock().await.color_scheme = if cs == "null" {
                None
            } else {
                Some(cs.to_string())
            };
        }
        if let Some(loc) = locale {
            // `setLocaleOverride` only drives Intl/ICU formatting. `navigator.language(s)` and
            // the Accept-Language header follow the user-agent override's `acceptLanguage`.
            // Chromium enforces ICU locale overrides per renderer process and returns
            // `CDP -32000: Another locale override is already in effect` when a second tab shares
            // a renderer process with an already-configured tab (or when emulation was applied at
            // target-attach time). Ignore that specific benign error so `setUserAgentOverride`
            // (which is per-page) still runs — matching upstream Playwright's `crPage.ts`.
            if let Err(e) = self
                .conn
                .call(
                    Some(&self.cdp_session_id),
                    "Emulation.setLocaleOverride",
                    Some(json!({ "locale": loc })),
                )
                .await
            {
                if !e.to_string().contains("Another locale override is already in effect") {
                    return Err(EngineError::coded(
                        ErrorCode::InvalidRequest,
                        format!("locale '{loc}' was rejected by the browser: {e}"),
                        false,
                    ));
                }
            }
            let cached_ua_params = {
                let guard = self.context_emulation.lock().await;
                if guard.locale.as_deref() == Some(loc) {
                    guard.ua_override.clone()
                } else {
                    None
                }
            };
            let ua_params = if let Some(ref custom_ua) = self.user_agent {
                json!({
                    "userAgent": custom_ua,
                    "acceptLanguage": loc,
                })
            } else if let Some(cached) = cached_ua_params {
                cached
            } else {
                let mut user_agent = self
                    .eval_json("navigator.userAgent", false)
                    .await
                    .ok()
                    .and_then(|v| v.as_str().map(ToString::to_string))
                    .filter(|ua| !ua.is_empty());
                // Overriding the user agent drops the client hints (`navigator.userAgentData`,
                // `Sec-CH-UA*`) unless they are passed back: read them and send them along.
                let mut ua_metadata = if user_agent.is_some() {
                    self.eval_json(UA_METADATA_JS, true)
                        .await
                        .ok()
                        .filter(|v| v.is_object())
                } else {
                    None
                };
                // The page is often still `about:blank` (where hints are not exposed) or its
                // initial execution context isn't ready yet (so `eval_json("navigator.userAgent")`
                // fails): fall back to `Browser.getVersion` for both `userAgent` and client hints.
                if user_agent.is_none() || ua_metadata.is_none() {
                    if let Ok(version) = self.conn.call(None, "Browser.getVersion", None).await {
                        if user_agent.is_none() {
                            user_agent = version["userAgent"]
                                .as_str()
                                .map(ToString::to_string)
                                .filter(|ua| !ua.is_empty());
                        }
                        if ua_metadata.is_none() {
                            if let Some(ua) = user_agent.as_deref() {
                                ua_metadata = derive_ua_metadata(
                                    ua,
                                    version["product"].as_str().unwrap_or_default(),
                                    Some(self.binary_path.as_ref()),
                                    host_os_version(),
                                );
                            }
                        }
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
            {
                let mut emu = self.context_emulation.lock().await;
                emu.locale = Some(loc.to_string());
                emu.ua_override = Some(ua_params.clone());
            }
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
            if let Err(e) = self
                .conn
                .call(
                    Some(&self.cdp_session_id),
                    "Emulation.setTimezoneOverride",
                    Some(json!({ "timezoneId": tz })),
                )
                .await
            {
                if !e.to_string().contains("Timezone override is already in effect") {
                    return Err(EngineError::coded(
                        ErrorCode::InvalidRequest,
                        format!("timezone '{tz}' was rejected by the browser: {e}"),
                        false,
                    ));
                }
            }
            self.context_emulation.lock().await.timezone_id = Some(tz.to_string());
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
            .insert(id.clone(), Arc::new(RawCdpSession::new(rx, Some(id.clone()))));
        Ok(id)
    }

    async fn cdp_session_send(
        &self,
        cdp_session_id: &str,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, EngineError> {
        let session = self.raw_session(cdp_session_id).await?;
        if session.is_detached() {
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
        Ok(session.poll(after_seq, timeout_ms).await)
    }

    async fn cdp_session_detach(&self, cdp_session_id: &str) -> Result<(), EngineError> {
        let session = self.raw_sessions.lock().await.remove(cdp_session_id);
        if let Some(session) = session {
            session.mark_detached();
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
        position: Option<(f64, f64)>,
    ) -> Result<ActionPointResult, EngineError> {
        let val = if !self.javascript_enabled {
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
        engine_shared::parse_strict_locator_action_value(&val, || {
            crate::isolated_world::describe_loc_target_backend_node_id(
                &self.conn,
                &self.telemetry,
                &self.cdp_session_id,
                &self.target_id,
            )
        })
        .await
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
        let eval_res = if !self.javascript_enabled {
            engine_shared::poll_query_locator_js_disabled(
                chain,
                query,
                timeout_ms,
                Self::is_nav_interrupted,
                |script| async move {
                    if user_main_world {
                        self.eval_json_with_timeout(&script, true, 5_000).await
                    } else {
                        self.eval_internal_json_with_timeout(&script, true, 5_000)
                            .await
                    }
                },
            )
            .await
        } else if let (
            Some(c),
            LocatorQueryKind::Evaluate { expression, arg },
        ) = (chain.filter(|c| !chain_has_enter_frame(c)), query)
        {
            // Fast-path: wait/resolve strict target in `"playright"` isolated world (~150 B stub)
            // then bridge the single DOM node into main world for user function execution (0 leaked globals).
            let rpc_timeout = Duration::from_millis(timeout_ms)
                .saturating_add(Duration::from_secs(5))
                .max(Duration::from_secs(30));
            match self
                .eval_internal_with_nav_retry(timeout_ms, |rem| {
                    build_wait_for_evaluate_target_stub_js(c, rem)
                })
                .await
            {
                Ok(wait_val) if wait_val["ok"].as_bool() == Some(true) => {
                    match crate::isolated_world::bridge_playright_node_expr_to_main_world(
                        &self.conn,
                        &self.telemetry,
                        &self.cdp_session_id,
                        &self.target_id,
                        "window.__pr_eval_target",
                        None,
                        rpc_timeout,
                    )
                    .await
                    {
                        Ok(Some(main_obj)) if main_obj["objectId"].as_str().is_some() => {
                            let main_oid = main_obj["objectId"].as_str().unwrap();
                            let fn_decl = format!(
                                "async function(arg) {{ try {{ const USER_FN = (\n{expression}\n); const v = await Promise.resolve(USER_FN(this, arg === null ? undefined : arg)); return {{ ok: true, value: v === undefined ? {{ __pr_undef: 1 }} : {{ __pr_val: v }} }}; }} catch (e) {{ return {{ ok: true, value: {{ __pr_eval_error: String((e && e.message) || e) }} }}; }} }}"
                            );
                            let call_res = self
                                .conn
                                .call_with_timeout(
                                    Some(&self.cdp_session_id),
                                    "Runtime.callFunctionOn",
                                    Some(json!({
                                        "objectId": main_oid,
                                        "functionDeclaration": fn_decl,
                                        "arguments": [{ "value": arg }],
                                        "awaitPromise": true,
                                        "returnByValue": true,
                                    })),
                                    rpc_timeout,
                                )
                                .await;
                            self.release_object(main_oid).await;
                            match call_res {
                                Ok(r) => {
                                    if let Some(exc) = r.get("exceptionDetails") {
                                        let msg = exc["exception"]["description"]
                                            .as_str()
                                            .or_else(|| exc["text"].as_str())
                                            .unwrap_or("JS evaluation error");
                                        Err(EngineError::coded(
                                            ErrorCode::ScriptEvaluationError,
                                            msg.to_string(),
                                            false,
                                        ))
                                    } else {
                                        Ok(r["result"]["value"].clone())
                                    }
                                }
                                Err(e) => Err(e),
                            }
                        }
                        _ => {
                            self.eval_with_nav_retry(timeout_ms, |rem| {
                                build_query_locator_js(chain, query, rem)
                            })
                            .await
                        }
                    }
                }
                other => other,
            }
        } else if let (
            Some(c),
            LocatorQueryKind::EvaluateAll { expression, arg },
        ) = (chain.filter(|c| !chain_has_enter_frame(c)), query)
        {
            let rpc_timeout = Duration::from_millis(timeout_ms)
                .saturating_add(Duration::from_secs(5))
                .max(Duration::from_secs(30));
            let collect_res = self
                .eval_internal_json_with_timeout(
                    &build_collect_evaluate_all_targets_stub_js(c),
                    false,
                    timeout_ms.max(5_000),
                )
                .await;
            match collect_res {
                Ok(v) if v["count"].as_u64() == Some(0) => {
                    let arg_json = json!(arg);
                    let expr = format!(
                        "(async () => {{ try {{ const USER_FN = (\n{expression}\n); const USER_ARG = {arg_json}; const v = await Promise.resolve(USER_FN([], USER_ARG === null ? undefined : USER_ARG)); return {{ ok: true, value: v === undefined ? {{ __pr_undef: 1 }} : {{ __pr_val: v }} }}; }} catch (e) {{ return {{ ok: true, value: {{ __pr_eval_error: String((e && e.message) || e) }} }}; }} }})()"
                    );
                    self.eval_json_with_timeout(&expr, true, timeout_ms.max(5_000))
                        .await
                }
                Ok(v) if v["count"].as_u64().is_some_and(|n| n <= 64) => {
                    static EVAL_ALL_GROUP_SEQ: AtomicU64 = AtomicU64::new(1);
                    let eval_all_group = format!(
                        "playright-eval-all-{}",
                        EVAL_ALL_GROUP_SEQ.fetch_add(1, Ordering::Relaxed)
                    );
                    let bridged =
                        crate::isolated_world::bridge_playright_nodes_array_expr_to_main_world(
                            &self.conn,
                            &self.telemetry,
                            &self.cdp_session_id,
                            &self.target_id,
                            "window.__pr_eval_targets || []",
                            Some(eval_all_group.as_str()),
                            rpc_timeout,
                        )
                        .await;
                    let global_res = self
                        .conn
                        .call_with_timeout(
                            Some(&self.cdp_session_id),
                            "Runtime.evaluate",
                            Some(json!({
                                "expression": "globalThis",
                                "objectGroup": &eval_all_group,
                                "returnByValue": false,
                            })),
                            rpc_timeout,
                        )
                        .await;
                    let outcome = match (bridged, global_res) {
                        (Ok(objs), Ok(gres))
                            if gres["result"]["objectId"].as_str().is_some() =>
                        {
                            let global_oid = gres["result"]["objectId"].as_str().unwrap();
                            let mut args = Vec::with_capacity(objs.len() + 1);
                            args.push(json!({ "value": arg }));
                            for obj in &objs {
                                if let Some(oid) = obj["objectId"].as_str() {
                                    args.push(json!({ "objectId": oid }));
                                }
                            }
                            let fn_decl = format!(
                                "async function(arg) {{ const els = Array.prototype.slice.call(arguments, 1); try {{ const USER_FN = (\n{expression}\n); const v = await Promise.resolve(USER_FN(els, arg === null ? undefined : arg)); return {{ ok: true, value: v === undefined ? {{ __pr_undef: 1 }} : {{ __pr_val: v }} }}; }} catch (e) {{ return {{ ok: true, value: {{ __pr_eval_error: String((e && e.message) || e) }} }}; }} }}"
                            );
                            match self
                                .conn
                                .call_with_timeout(
                                    Some(&self.cdp_session_id),
                                    "Runtime.callFunctionOn",
                                    Some(json!({
                                        "objectId": global_oid,
                                        "functionDeclaration": fn_decl,
                                        "arguments": args,
                                        "awaitPromise": true,
                                        "returnByValue": true,
                                    })),
                                    rpc_timeout,
                                )
                                .await
                            {
                                Ok(r) => {
                                    if let Some(exc) = r.get("exceptionDetails") {
                                        let msg = exc["exception"]["description"]
                                            .as_str()
                                            .or_else(|| exc["text"].as_str())
                                            .unwrap_or("JS evaluation error");
                                        Err(EngineError::coded(
                                            ErrorCode::ScriptEvaluationError,
                                            msg.to_string(),
                                            false,
                                        ))
                                    } else {
                                        Ok(r["result"]["value"].clone())
                                    }
                                }
                                Err(e) => Err(e),
                            }
                        }
                        _ => {
                            self.eval_with_nav_retry(timeout_ms, |rem| {
                                build_query_locator_js(chain, query, rem)
                            })
                            .await
                        }
                    };
                    self.conn.send_fire_and_forget(
                        Some(&self.cdp_session_id),
                        "Runtime.releaseObjectGroup",
                        Some(json!({ "objectGroup": eval_all_group })),
                    );
                    outcome
                }
                _ => {
                    self.eval_with_nav_retry(timeout_ms, |rem| {
                        build_query_locator_js(chain, query, rem)
                    })
                    .await
                }
            }
        } else if user_main_world {
            self.eval_with_nav_retry(timeout_ms, |rem| build_query_locator_js(chain, query, rem))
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
        if !self.javascript_enabled {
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
        crate::isolated_world::probe_focused_field_is_secret(
            &self.conn,
            &self.telemetry,
            &self.cdp_session_id,
            &self.target_id,
            after_press,
        )
        .await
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

        let mut res = self
            .conn
            .call(
                Some(&self.cdp_session_id),
                "Runtime.callFunctionOn",
                Some(json!({
                    "objectId": obj_id,
                    "functionDeclaration": EXTRACT_RESILIENT_SELECTOR_STUB_FN_JS,
                    "arguments": [{ "value": fallback_css }],
                    "returnByValue": true,
                })),
            )
            .await;
        if let Ok(ref r) = res {
            if r["result"]["value"].as_str() == Some(LOCATOR_RUNTIME_SENTINEL) {
                res = self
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
            }
        }
        self.release_object(&obj_id).await;
        let res = res?;

        Ok(res["result"]["value"].as_str().map(ToString::to_string))
    }

    async fn set_fetch_patterns(&self, patterns: Vec<String>) -> Result<(), EngineError> {
        let cur_creds = self.http_credentials.lock().await.clone();
        let has_proxy_auth = self.proxy_credentials.is_some();
        if patterns.is_empty() {
            let fallback_fetch =
                compute_fetch_enable_params(&[], cur_creds.as_ref(), has_proxy_auth);
            let (drained, oopif_sids) = {
                let mut guard = self.telemetry.lock().await;
                guard.has_user_routes = false;
                guard.user_route_patterns.clear();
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
        let enable_params =
            compute_fetch_enable_params(&patterns, cur_creds.as_ref(), has_proxy_auth)
                .expect("non-empty patterns always produces Fetch.enable params");
        let oopif_sids: Vec<String> = {
            let mut guard = self.telemetry.lock().await;
            guard.has_user_routes = true;
            guard.user_route_patterns = patterns;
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
        let cur_creds = self.http_credentials.lock().await.clone();
        // Before the request goes on: its response may be reported as soon as it does.
        let (pending_auth_headers, target_sid, effective_continue_headers) = {
            let mut guard = self.telemetry.lock().await;
            let rewritten_url = match &resolution {
                RouteResolution::Continue { url, .. } => url.as_deref(),
                _ => None,
            };
            if matches!(
                &resolution,
                RouteResolution::Continue {
                    headers: Some(_),
                    ..
                }
            ) {
                guard.mark_intercept_headers_overridden(intercept_id);
            }
            guard.settle_intercept(intercept_id, rewritten_url);
            let auth = guard.pending_auth_intercept_headers.remove(intercept_id);
            let sid = guard
                .intercept_sessions
                .remove(intercept_id)
                .unwrap_or_else(|| self.cdp_session_id.clone());

            let effective_hdrs = match &resolution {
                RouteResolution::Fulfill { .. } | RouteResolution::Abort { .. } => {
                    guard.auth_request_meta.remove(intercept_id);
                    None
                }
                RouteResolution::Continue {
                    url,
                    method,
                    headers,
                    post_data_base64,
                } => {
                    let target_origin_matches = match (url.as_deref(), cur_creds.as_ref()) {
                        (Some(rewritten), Some(creds)) => creds
                            .origin
                            .as_deref()
                            .is_none_or(|o| origins_match(o, rewritten)),
                        _ => true,
                    };
                    let effective = match (headers, &auth) {
                        (Some(hdrs), Some(auth_hdrs)) => {
                            let mut merged = hdrs.clone();
                            if target_origin_matches
                                && !merged.keys().any(|k| k.eq_ignore_ascii_case("authorization"))
                            {
                                if let Some(auth_val) = auth_hdrs.get("Authorization") {
                                    merged.insert("Authorization".to_string(), auth_val.clone());
                                }
                            }
                            Some(merged)
                        }
                        (Some(hdrs), None) => Some(hdrs.clone()),
                        (None, Some(auth_hdrs)) if target_origin_matches => Some(auth_hdrs.clone()),
                        (None, _) => None,
                    };
                    if let Some(meta) = guard.auth_request_meta.get_mut(intercept_id) {
                        if let Some(u) = url {
                            meta.url = u.clone();
                        }
                        if let Some(m) = method {
                            meta.method = m.clone();
                        }
                        if let Some(ref hdrs) = effective {
                            meta.headers = hdrs.clone();
                        }
                        if let Some(b64) = post_data_base64 {
                            match base64::engine::general_purpose::STANDARD.decode(b64) {
                                Ok(bytes) => {
                                    meta.post_data = Some(bytes);
                                    meta.post_data_incomplete = false;
                                }
                                Err(_) => {
                                    meta.post_data = None;
                                    meta.post_data_incomplete = true;
                                }
                            }
                        }
                    }
                    effective
                }
            };
            (auth, sid, effective_hdrs)
        };
        let _ = pending_auth_headers;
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
                headers: _,
                post_data_base64,
            } => {
                let mut params = json!({ "requestId": intercept_id });
                if let Some(u) = url {
                    params["url"] = json!(u);
                }
                if let Some(m) = method {
                    params["method"] = json!(m);
                }
                if let Some(hdrs) = effective_continue_headers {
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
        let (browser_context_id, is_default_context) = {
            let g = self.telemetry.lock().await;
            (g.browser_context_id.clone(), g.is_default_context)
        };
        if !is_default_context && browser_context_id.is_empty() {
            return Ok(Vec::new());
        }
        let non_default_contexts: HashSet<String> = if is_default_context {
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
        let res = self
            .conn
            .call_with_timeout(None, "Target.getTargets", None, Duration::from_secs(5))
            .await?;
        let mut out = Vec::new();
        let mut live_ids = HashSet::new();
        if let Some(list) = res["targetInfos"].as_array() {
            for info in list {
                let target_bctx = info["browserContextId"].as_str();
                let matches_ctx = if is_default_context {
                    match target_bctx {
                        None | Some("") => true,
                        Some(id) => {
                            (!browser_context_id.is_empty() && id == browser_context_id)
                                || !non_default_contexts.contains(id)
                        }
                    }
                } else {
                    target_bctx == Some(browser_context_id.as_str())
                };
                if info["type"].as_str() == Some("service_worker") && matches_ctx {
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
        let (is_dedicated, existing_sw_sid, browser_context_id, is_default_context) = {
            let guard = self.telemetry.lock().await;
            let dedicated = guard.workers.iter().any(|w| w.worker_id == worker_id);
            let sw_sid = guard.service_worker_sessions.get(worker_id).cloned();
            (
                dedicated,
                sw_sid,
                guard.browser_context_id.clone(),
                guard.is_default_context,
            )
        };

        let target_sid = if is_dedicated {
            worker_id.to_string()
        } else if let Some(sid) = existing_sw_sid {
            sid
        } else {
            // Check if `worker_id` is a live service_worker target in this context and attach.
            let non_default_contexts: HashSet<String> = if is_default_context {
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
            let res = self
                .conn
                .call_with_timeout(None, "Target.getTargets", None, Duration::from_secs(5))
                .await?;
            let is_sw = res["targetInfos"].as_array().is_some_and(|list| {
                list.iter().any(|info| {
                    let target_bctx = info["browserContextId"].as_str();
                    let matches_ctx = if is_default_context {
                        match target_bctx {
                            None | Some("") => true,
                            Some(id) => {
                                (!browser_context_id.is_empty() && id == browser_context_id)
                                    || !non_default_contexts.contains(id)
                            }
                        }
                    } else {
                        browser_context_id.is_empty()
                            || target_bctx == Some(browser_context_id.as_str())
                    };
                    info["type"].as_str() == Some("service_worker")
                        && info["targetId"].as_str() == Some(worker_id)
                        && matches_ctx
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
        self.eval_in_frame_inner(frame_id, expression, await_promise, timeout_ms, false)
            .await
    }

    async fn eval_in_frame_main_world(
        &self,
        frame_id: &str,
        expression: &str,
        await_promise: bool,
        timeout_ms: Option<u64>,
    ) -> Result<Value, EngineError> {
        self.eval_in_frame_inner(frame_id, expression, await_promise, timeout_ms, true)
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
            playright_protocol::validate_referer_header(r)
                .map_err(|msg| EngineError::coded(ErrorCode::InvalidRequest, msg, false))?;
        }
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

        let mut nav_params = json!({
            "url": url,
            "frameId": frame_id,
        });
        if let Some(r) = referer.filter(|s| !s.is_empty()) {
            nav_params["referrer"] = json!(r);
            nav_params["referrerPolicy"] = json!("unsafeUrl");
        }

        let nav_res = self
            .conn
            .call_with_timeout(
                Some(&cdp_sid),
                "Page.navigate",
                Some(nav_params),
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
        if let Some(chain) = locator {
            if frame_id.is_none() && !chain_has_enter_frame(chain) {
                let expr = build_query_chain_first_stub_js(chain);
                if let Some(main_obj) =
                    crate::isolated_world::bridge_playright_node_expr_to_main_world(
                        &self.conn,
                        &self.telemetry,
                        &self.cdp_session_id,
                        &self.target_id,
                        &expr,
                        Some(PLAYRIGHT_REFS_OBJECT_GROUP),
                        Duration::from_secs(10),
                    )
                    .await?
                {
                    let desc = self
                        .remote_object_to_descriptor(&main_obj, &self.cdp_session_id, None)
                        .await;
                    if desc.handle_id.is_some() && desc.is_element {
                        return Ok(Some(desc));
                    }
                    if let Some(oid) = desc.handle_id.as_deref() {
                        let _ = self.release_handle(oid).await;
                    }
                }
                return Ok(None);
            }
        }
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
        if let Some(chain) = locator {
            if frame_id.is_none() && !chain_has_enter_frame(chain) {
                let expr = build_query_chain_all_stub_js(chain);
                let main_objs =
                    crate::isolated_world::bridge_playright_nodes_array_expr_to_main_world(
                        &self.conn,
                        &self.telemetry,
                        &self.cdp_session_id,
                        &self.target_id,
                        &expr,
                        Some(PLAYRIGHT_REFS_OBJECT_GROUP),
                        Duration::from_secs(10),
                    )
                    .await?;
                let mut out = Vec::with_capacity(main_objs.len());
                for obj in &main_objs {
                    let d = self
                        .remote_object_to_descriptor(obj, &self.cdp_session_id, None)
                        .await;
                    if d.handle_id.is_some() && d.is_element {
                        out.push(d);
                    } else if let Some(oid) = d.handle_id.as_deref() {
                        let _ = self.release_handle(oid).await;
                    }
                }
                return Ok(out);
            }
        }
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
    async fn eval_in_frame_inner(
        &self,
        frame_id: &str,
        expression: &str,
        await_promise: bool,
        timeout_ms: Option<u64>,
        main_world_only: bool,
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

        let total_budget = Duration::from_millis(timeout_ms.unwrap_or(30_000));
        let eval_start = tokio::time::Instant::now();

        // For an in-process subframe whose executionContextCreated hasn't arrived yet, wait briefly.
        // Cap wait by both a bounded 500ms ceiling (so scriptless sandboxed iframes never stall
        // every clock.* tick for seconds) and the caller's total `timeout_ms`.
        if ctx_id.is_none() && !is_session_root {
            let wait_budget = Duration::from_millis(500).min(total_budget);
            let wait_deadline = eval_start + wait_budget;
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
                    return Err(EngineError::coded(
                        ErrorCode::InvalidRequest,
                        format!("frame '{frame_id}' was detached or not found"),
                        false,
                    ));
                }
            }
        }

        if ctx_id.is_none() && !is_session_root {
            if main_world_only {
                return Err(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    format!("frame '{frame_id}' main world execution context unavailable"),
                    false,
                ));
            }
            // Last resort for an in-process subframe without a default contextId: create an isolated world.
            let world_res = self
                .conn
                .call_with_timeout(
                    Some(&cdp_sid),
                    "Page.createIsolatedWorld",
                    Some(json!({
                        "frameId": frame_id,
                        "worldName": "playright_frame_eval",
                        "grantUniveralAccess": false,
                    })),
                    Duration::from_secs(2).min(
                        total_budget
                            .saturating_sub(eval_start.elapsed())
                            .max(Duration::from_millis(1)),
                    ),
                )
                .await
                .map_err(|_| {
                    EngineError::coded(
                        ErrorCode::InvalidRequest,
                        format!("frame '{frame_id}' was detached or execution context unavailable"),
                        false,
                    )
                })?;
            ctx_id = world_res["executionContextId"].as_i64();
            if ctx_id.is_none() {
                return Err(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    format!("frame '{frame_id}' was detached or execution context unavailable"),
                    false,
                ));
            }
        }

        if ctx_id.is_none() && !is_session_root {
            return Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                format!("frame '{frame_id}' was detached or execution context unavailable"),
                false,
            ));
        }

        let remaining = total_budget.saturating_sub(eval_start.elapsed());
        if remaining.is_zero() {
            return Err(EngineError::coded(
                ErrorCode::SettleTimeout,
                format!("eval_in_frame timed out after {}ms", total_budget.as_millis()),
                false,
            ));
        }

        let mut params = json!({
            "expression": expression,
            "awaitPromise": await_promise,
            "returnByValue": true,
        });
        if let Some(cid) = ctx_id {
            params["contextId"] = json!(cid);
        }

        let res = self
            .conn
            .call_with_timeout(Some(&cdp_sid), "Runtime.evaluate", Some(params), remaining)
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
}

