use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use playright_engine::{
    ActionPointResult, CookieRecord, EngineError, HibernatedTabState, HitTarget, LocatorMode,
};
use playright_protocol::{
    ContextCapsule, CookieInputSpec, ElementRefSummary, ErrorCode, PageUrlStamp,
    TabLifecycleState, TelemetryDelta,
};

use crate::session::{locator_near_matches, CodedAppError, DaemonState, SessionEntry};

static SCREENSHOT_STYLE_SEQ: AtomicU64 = AtomicU64::new(1);

pub(super) fn next_screenshot_style_id() -> String {
    let seq = SCREENSHOT_STYLE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("__pr_shot_style_{seq}")
}

fn js_string_literal(s: &str) -> String {
    serde_json::to_string(s)
        .unwrap_or_else(|_| "\"\"".to_string())
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// Injects a temporary `<style>` element for screenshot capture strictly via `textContent`
/// (never `innerHTML`), tagged with a unique per-call DOM ID so removal is unambiguous.
pub(super) async fn inject_screenshot_style(
    page: &dyn playright_engine::EnginePage,
    style_id: &str,
    css: &str,
) {
    let id_js = js_string_literal(style_id);
    let css_js = js_string_literal(css);
    let script = format!(
        r#"(() => {{
  const id = {id_js};
  const existing = document.getElementById(id);
  if (existing) existing.remove();
  const s = document.createElement('style');
  s.id = id;
  s.setAttribute('data-playright-style', '1');
  s.textContent = {css_js};
  (document.head || document.documentElement)?.appendChild(s);
}})()"#
    );
    let _ = page.eval_json(&script, false).await;
}

/// Removes a previously injected temporary screenshot `<style>` element by its unique ID.
pub(super) async fn remove_screenshot_style(
    page: &dyn playright_engine::EnginePage,
    style_id: &str,
) {
    let id_js = js_string_literal(style_id);
    let script = format!("document.getElementById({id_js})?.remove()");
    let _ = page.eval_json(&script, false).await;
}

pub(super) enum TelemetryStream {
    Console,
    Network,
}

/// Names the locator in "matched 0 elements" failures and attaches elements that plausibly
/// are what it meant.
pub(super) async fn enrich_locator_error<T>(
    res: Result<T, CodedAppError>,
    entry: &SessionEntry,
    locator: &playright_protocol::LocatorChain,
) -> Result<T, CodedAppError> {
    let mut err = match res {
        Ok(v) => return Ok(v),
        Err(e) => e,
    };
    let zero = err.message.contains("matched 0 elements");
    if zero && !err.message.contains(": ") {
        err.message = format!("{}: {}", err.message, locator.describe());
    }
    let wants_near = zero
        || matches!(err.code, ErrorCode::ElementNotFound | ErrorCode::AssertionFailed);
    let has_near = err.details.as_ref().is_some_and(|d| d.near_matches.is_some());
    if wants_near && !has_near {
        if let Some(live) = entry.live.as_ref() {
            let near = locator_near_matches(live.page.as_ref(), locator).await;
            if !near.is_empty() {
                err.details.get_or_insert_with(Default::default).near_matches = Some(near);
            }
        }
    }
    Err(err)
}

/// Console (or network) events currently held for the session, regardless of the caller's
/// `--errors` filter, plus events evicted from the ring buffer since the last response.
pub(super) async fn count_recorded_telemetry(
    state: &DaemonState,
    session_id: &str,
    stream: TelemetryStream,
) -> Option<usize> {
    let fast = state.get_fast_session(session_id).await?;
    let tel = fast.telemetry.lock().await;
    let (in_buffer, dropped) = match stream {
        TelemetryStream::Console => (
            tel.events.iter().filter(|ev| crate::session::is_console_event(&ev.kind)).count(),
            tel.dropped_console,
        ),
        TelemetryStream::Network => (
            tel.events.iter().filter(|ev| crate::session::is_network_event(&ev.kind)).count(),
            tel.dropped_network,
        ),
    };
    Some(in_buffer + dropped as usize)
}

/// Runs a click-like `act` under Playwright's hit target check: when the page moved the element
/// away between the actionability check and the click, the click is blocked, and `act` runs
/// again at the element's new place, until `deadline`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn act_on_hit_target<F, Fut>(
    page: &dyn playright_engine::EnginePage,
    locator: &playright_protocol::LocatorChain,
    force: bool,
    position: Option<(f64, f64)>,
    timeout: u64,
    deadline: tokio::time::Instant,
    mut at: (f64, f64, Option<i64>),
    mut act: F,
) -> Result<(), CodedAppError>
where
    F: FnMut(f64, f64, Option<i64>) -> Fut,
    Fut: std::future::Future<Output = Result<(), EngineError>>,
{
    // Playwright's pauses between retries (`retryWithProgressAndTimeouts`).
    const BACKOFF_MS: [u64; 5] = [0, 20, 100, 100, 500];
    let mut retries = 0usize;
    // A click split by the page moving its element between its events is retried once: a page
    // that keeps doing it gets the click as Playwright gives it (judged on its first event).
    let mut split_retried = false;
    loop {
        let guard = if force {
            None
        } else {
            page.guard_hit_target().await.ok().flatten()
        };
        let outcome = act(at.0, at.1, at.2).await;
        let hit = match guard {
            Some(guard) => guard.finish().await,
            None => HitTarget::Reached,
        };
        let HitTarget::Missed(other) = hit else {
            return match outcome {
                Ok(()) => Ok(()),
                Err(err)
                    if err.code() == ErrorCode::ElementNotFound
                        && err.retryable()
                        && tokio::time::Instant::now() < deadline =>
                {
                    let pause =
                        std::time::Duration::from_millis(BACKOFF_MS[retries.min(BACKOFF_MS.len() - 1)]);
                    retries += 1;
                    tokio::time::sleep(pause).await;
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    let ap = page
                        .resolve_strict_locator_for_action(
                            locator,
                            LocatorMode::Pointer { force },
                            left.as_millis() as u64,
                            position,
                        )
                        .await
                        .map_err(CodedAppError::from_engine)?;
                    at = action_point(ap, locator)?;
                    continue;
                }
                Err(err) => Err(CodedAppError::from_engine(err)),
            };
        };
        let split = other.starts_with("split ");
        let pause = std::time::Duration::from_millis(BACKOFF_MS[retries.min(BACKOFF_MS.len() - 1)]);
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        // A split click reached its element first: without a retry (already spent, or no time
        // left for one) it stands, as in Playwright, rather than failing the action.
        if split && (split_retried || left <= pause) {
            return outcome.map_err(CodedAppError::from_engine);
        }
        split_retried |= split;
        retries += 1;
        if left <= pause {
            return Err(CodedAppError::simple(
                ErrorCode::ElementObscured,
                format!(
                    "Timeout {timeout}ms exceeded: {other} kept receiving the clicks aimed at {}",
                    locator.describe()
                ),
                false,
            ));
        }
        tokio::time::sleep(pause).await;
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let ap = page
            .resolve_strict_locator_for_action(
                locator,
                LocatorMode::Pointer { force },
                left.as_millis() as u64,
                position,
            )
            .await
            .map_err(CodedAppError::from_engine)?;
        at = action_point(ap, locator)?;
    }
}

/// The point to act on, or the error that says why there is none.
pub(super) fn action_point(
    ap: ActionPointResult,
    locator: &playright_protocol::LocatorChain,
) -> Result<(f64, f64, Option<i64>), CodedAppError> {
    match ap {
        ActionPointResult::Ready {
            x,
            y,
            backend_node_id,
        } => Ok((x, y, backend_node_id)),
        ActionPointResult::NotFound => Err(CodedAppError::simple(
            ErrorCode::ElementNotFound,
            format!("locator matched 0 elements: {}", locator.describe()),
            true,
        )),
        ActionPointResult::Ambiguous { count } => Err(CodedAppError::simple(
            ErrorCode::StrictModeViolation,
            format!("locator matched {count} elements: {}", locator.describe()),
            false,
        )),
        ActionPointResult::NotVisible => Err(CodedAppError::simple(
            ErrorCode::ElementNotVisible,
            "locator element is not visible",
            true,
        )),
        ActionPointResult::Disabled => Err(CodedAppError::simple(
            ErrorCode::ElementDisabled,
            "locator element is disabled",
            false,
        )),
        ActionPointResult::NotStable => Err(CodedAppError::simple(
            ErrorCode::ElementNotStable,
            "locator element is not stable",
            true,
        )),
        ActionPointResult::Obscured { blocker } => Err(CodedAppError::simple(
            ErrorCode::ElementObscured,
            format!("locator element obscured by {blocker}"),
            false,
        )),
    }
}

/// URL of the page after an action. After the smart settle (`settled`), the page's own answer,
/// as before. Otherwise a navigation may be pending: the engine's record of the latest commit
/// answers at once, where a question to the page would wait for the new document (Chromium
/// holds page commands meanwhile) or name the pending one (WebKit).
pub(super) async fn displayed_url(page: &dyn playright_engine::EnginePage, settled: bool) -> Option<String> {
    if !settled {
        if let Some((url, _)) = page.committed_url().await {
            return Some(url);
        }
    }
    match tokio::time::timeout(std::time::Duration::from_secs(2), page.current_url()).await {
        Ok(Ok(url)) => Some(url),
        _ => None,
    }
}

/// The main-frame URL after the session's latest navigation, if it navigated at all. The
/// engine records it as it reads events, in order with replies: no round-trip to the browser.
pub(super) async fn session_page_url(state: &DaemonState, session_id: &str) -> Option<PageUrlStamp> {
    if session_id.is_empty() {
        return None;
    }
    let page = state.route_pages.read().await.get(session_id).cloned()?;
    let (url, seq) = page.committed_url().await?;
    Some(PageUrlStamp { url, seq })
}

pub(super) async fn drain_session_telemetry(state: &DaemonState, session_id: &str) -> Option<TelemetryDelta> {
    if let Some(fast) = state.get_fast_session(session_id).await {
        let mut delta = fast.telemetry.lock().await.drain_delta();
        delta.events = std::mem::take(&mut delta.events)
            .into_iter()
            .map(|ev| ev.without_network_detail())
            .collect();
        if delta.events.is_empty() && delta.total_dropped == 0 {
            None
        } else {
            Some(delta)
        }
    } else {
        None
    }
}

/// The live page of a session for a CDP session command; a closed or frozen page has lost its
/// CDP sessions, which is an error for the caller rather than a silent no-op.
pub(super) async fn cdp_session_page(
    state: &DaemonState,
    session_id: &str,
) -> Result<Arc<dyn playright_engine::EnginePage>, CodedAppError> {
    state.route_pages.read().await.get(session_id).cloned().ok_or_else(|| {
        CodedAppError::simple(
            ErrorCode::InvalidRequest,
            "CDP session is detached (its page was closed)",
            false,
        )
    })
}

pub(super) fn build_cached_capsule(
    entry: &crate::session::SessionEntry,
    elapsed_ms: u64,
) -> ContextCapsule {
    let state_opt: Option<HibernatedTabState> =
        if entry.state == TabLifecycleState::Cold && entry.hibernated_file.exists() {
            std::fs::read(&entry.hibernated_file)
                .ok()
                .and_then(|b| rmp_serde::from_slice(&b).ok())
        } else {
            None
        };

    let (url, title, frame_path, dirty_warn) = if let Some(st) = state_opt {
        (
            st.url,
            st.title,
            st.last_som_screenshot_path.or_else(|| entry.last_frame_path.clone()),
            st.dirty_live_state_warning,
        )
    } else {
        (
            entry.url.clone(),
            entry.title.clone(),
            entry.last_frame_path.clone(),
            entry.dirty_live_state_warning,
        )
    };

    let refs = entry
        .last_elements
        .iter()
        .enumerate()
        .map(|(idx, item)| ElementRefSummary {
            ref_id: (idx + 1) as u32,
            role: item.role.clone(),
            name: item.name.clone(),
            value: item.value.clone(),
            placeholder: item.placeholder.clone(),
            test_id: crate::session::extract_test_id_from_css(&item.fallback_css),
            disabled: item.disabled,
            checked: item.checked,
            x: item.x,
            y: item.y,
            width: item.width,
            height: item.height,
        })
        .collect();

    ContextCapsule {
        session_id: entry.session_id.clone(),
        engine: entry.engine_kind,
        state: entry.state,
        elapsed_ms,
        rehydrated: false,
        dirty_live_state_warning: dirty_warn,
        settled: true,
        settle_warning: None,
        url,
        title,
        http_status: None,
        frame_path,
        raw_frame_path: entry
            .last_raw_frame_path
            .clone()
            .filter(|p| std::path::Path::new(p).exists()),
        frame_width: entry.last_frame_w,
        frame_height: entry.last_frame_h,
        frame_bytes: entry.last_frame_bytes,
        viewport_width: Some(entry.viewport.width),
        viewport_height: Some(entry.viewport.height),
        refs,
        batch_steps_completed: None,
    }
}

fn split_url_scheme_host_path(raw: &str) -> Option<(String, String, String)> {
    let (scheme, rest) = raw.split_once("://")?;
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let raw_authority = &rest[..auth_end];
    let authority = raw_authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(raw_authority);
    let path_and_query = &rest[auth_end..];
    let path_raw = if path_and_query.starts_with('/') {
        path_and_query
    } else {
        "/"
    };
    let host_no_port = if authority.starts_with('[') {
        authority
            .split_once(']')
            .map(|(h, _)| format!("{h}]"))
            .unwrap_or_else(|| authority.to_string())
    } else {
        authority
            .split_once(':')
            .map(|(h, _)| h)
            .unwrap_or(authority)
            .to_string()
    };
    let clean_path = path_raw.split(['?', '#']).next().unwrap_or("/");
    let clean_path = if clean_path.is_empty() { "/" } else { clean_path };
    Some((
        scheme.to_ascii_lowercase(),
        host_no_port.to_ascii_lowercase(),
        clean_path.to_string(),
    ))
}

fn default_cookie_path_from_uri(req_path: &str) -> String {
    if req_path.is_empty() || !req_path.starts_with('/') || req_path == "/" {
        return "/".to_string();
    }
    match req_path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => req_path[..idx].to_string(),
    }
}

pub(super) fn cookie_matches_urls(c: &CookieRecord, urls: &[String]) -> bool {
    if urls.is_empty() {
        return true;
    }
    let ck_domain = c.domain.trim_start_matches('.').to_ascii_lowercase();
    let ck_path = if c.path.is_empty() { "/" } else { c.path.as_str() };
    urls.iter().any(|u| {
        let Some((scheme, host, req_path)) = split_url_scheme_host_path(u) else {
            return false;
        };
        if c.secure && scheme != "https" && scheme != "wss" {
            return false;
        }
        let domain_ok = host == ck_domain
            || (c.domain.starts_with('.') && host.ends_with(&format!(".{ck_domain}")));
        let path_ok = req_path == ck_path
            || (req_path.starts_with(ck_path)
                && (ck_path.ends_with('/')
                    || req_path.as_bytes().get(ck_path.len()) == Some(&b'/')));
        domain_ok && path_ok
    })
}

pub(super) fn cookie_to_pw_json(c: CookieRecord) -> serde_json::Value {
    let mut obj = serde_json::json!({
        "name": c.name,
        "value": c.value,
        "domain": c.domain,
        "path": c.path,
        "expires": c.expires.unwrap_or(-1.0),
        "httpOnly": c.http_only,
        "secure": c.secure,
    });
    if let Some(ss) = c.same_site {
        obj["sameSite"] = serde_json::Value::String(ss);
    }
    obj
}

pub(super) fn parse_cookie_inputs(
    inputs: Vec<CookieInputSpec>,
) -> Result<Vec<CookieRecord>, Box<CodedAppError>> {
    let mut out = Vec::with_capacity(inputs.len());
    for spec in inputs {
        let has_url = spec.url.as_ref().is_some_and(|u| !u.is_empty());
        let has_domain = spec.domain.as_ref().is_some_and(|d| !d.is_empty());
        if has_url && (has_domain || spec.path.is_some()) {
            return Err(Box::new(CodedAppError::simple(
                ErrorCode::InvalidRequest,
                format!(
                    "cookie '{}' cannot specify both 'url' and 'domain'/'path'",
                    spec.name
                ),
                false,
            )));
        }
        let (url, domain, path, default_secure) = match (&spec.domain, &spec.url) {
            (Some(d), _) if !d.is_empty() => (
                None,
                d.clone(),
                spec.path.clone().unwrap_or_else(|| "/".to_string()),
                false,
            ),
            (_, Some(u)) if !u.is_empty() => {
                let Some((scheme, host, uri_path)) = split_url_scheme_host_path(u) else {
                    return Err(Box::new(CodedAppError::simple(
                        ErrorCode::InvalidRequest,
                        format!("invalid cookie url '{u}'"),
                        false,
                    )));
                };
                (
                    Some(u.clone()),
                    host,
                    default_cookie_path_from_uri(&uri_path),
                    scheme == "https",
                )
            }
            _ => {
                return Err(Box::new(CodedAppError::simple(
                    ErrorCode::InvalidRequest,
                    format!("cookie '{}' requires either 'domain' or 'url'", spec.name),
                    false,
                )));
            }
        };
        out.push(CookieRecord {
            name: spec.name,
            value: spec.value,
            url,
            domain,
            path,
            expires: spec.expires.filter(|e| *e >= 0.0),
            http_only: spec.http_only.unwrap_or(false),
            secure: spec.secure.unwrap_or(default_secure),
            same_site: spec.same_site,
        });
    }
    Ok(out)
}

/// Sets the main document's HTTP status on a capsule. Only HTTP documents have one (`data:`,
/// `about:` and `file:` do not).
pub(super) async fn attach_http_status(capsule: &mut playright_protocol::ContextCapsule, entry: &SessionEntry) {
    if !(capsule.url.starts_with("http://") || capsule.url.starts_with("https://")) {
        return;
    }
    if let Some(live) = entry.live.as_ref() {
        capsule.http_status = live.page.document_http_status().await;
    }
}

/// Permission names Playwright 1.65 accepts in `context.grantPermissions`.
const KNOWN_PERMISSIONS: &[&str] = &[
    "geolocation",
    "midi",
    "midi-sysex",
    "notifications",
    "camera",
    "microphone",
    "background-sync",
    "ambient-light-sensor",
    "accelerometer",
    "gyroscope",
    "magnetometer",
    "clipboard-read",
    "clipboard-write",
    "payment-handler",
    "storage-access",
    "local-fonts",
    "local-network-access",
    "screen-wake-lock",
];

pub(super) fn is_known_permission(name: &str) -> bool {
    KNOWN_PERMISSIONS.contains(&name)
}

/// `new URL(origin).origin` for an http(s) origin or URL: `scheme://host[:port]`, default port dropped.
pub(super) fn validate_geolocation(geo: &playright_protocol::GeolocationSpec) -> Result<(), CodedAppError> {
    if !geo.latitude.is_finite() || !(-90.0..=90.0).contains(&geo.latitude) {
        return Err(CodedAppError::from_engine(EngineError::coded(
            ErrorCode::InvalidRequest,
            format!(
                "geolocation.latitude: expected a number between -90 and 90, got {}",
                geo.latitude
            ),
            false,
        )));
    }
    if !geo.longitude.is_finite() || !(-180.0..=180.0).contains(&geo.longitude) {
        return Err(CodedAppError::from_engine(EngineError::coded(
            ErrorCode::InvalidRequest,
            format!(
                "geolocation.longitude: expected a number between -180 and 180, got {}",
                geo.longitude
            ),
            false,
        )));
    }
    if let Some(acc) = geo.accuracy {
        if !acc.is_finite() || acc < 0.0 {
            return Err(CodedAppError::from_engine(EngineError::coded(
                ErrorCode::InvalidRequest,
                format!("geolocation.accuracy: expected a non-negative number, got {acc}"),
                false,
            )));
        }
    }
    Ok(())
}

pub(super) fn validate_http_credentials(
    creds: &mut playright_protocol::HttpCredentialsSpec,
) -> Result<(), CodedAppError> {
    if creds
        .username
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == 0)
    {
        return Err(CodedAppError::from_engine(EngineError::coded(
            ErrorCode::InvalidRequest,
            "httpCredentials.username: must not contain CR, LF, or NUL characters".to_string(),
            false,
        )));
    }
    if creds
        .password
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == 0)
    {
        return Err(CodedAppError::from_engine(EngineError::coded(
            ErrorCode::InvalidRequest,
            "httpCredentials.password: must not contain CR, LF, or NUL characters".to_string(),
            false,
        )));
    }
    if let Some(ref send) = creds.send {
        if send != "unauthorized" && send != "always" {
            return Err(CodedAppError::from_engine(EngineError::coded(
                ErrorCode::InvalidRequest,
                format!(
                    "httpCredentials.send: expected \"unauthorized\" or \"always\", got \"{send}\""
                ),
                false,
            )));
        }
    }
    if let Some(origin) = creds.origin.as_deref() {
        if origin.trim().is_empty() {
            creds.origin = None;
        } else {
            let normalized = normalize_origin(origin).ok_or_else(|| {
                CodedAppError::from_engine(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    format!("httpCredentials.origin: invalid URL \"{origin}\""),
                    false,
                ))
            })?;
            creds.origin = Some(normalized);
        }
    }
    Ok(())
}

pub(super) fn normalize_origin(raw: &str) -> Option<String> {
    let (scheme, rest) = raw.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?.to_ascii_lowercase();
    if authority.is_empty() {
        return None;
    }
    let default_port = if scheme == "https" { ":443" } else { ":80" };
    let authority = authority.strip_suffix(default_port).unwrap_or(&authority);
    Some(format!("{scheme}://{authority}"))
}

/// Puts the modifier keys back as they were when dropped before it was disarmed (the action
/// future was cancelled): Playwright restores them after the action too.
struct ModifierRestore {
    page: std::sync::Arc<dyn playright_engine::EnginePage>,
    previous: Vec<String>,
    armed: bool,
}

impl Drop for ModifierRestore {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let page = self.page.clone();
        let previous = std::mem::take(&mut self.previous);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _ = page.set_modifiers(&previous).await;
            });
        }
    }
}

/// Run `action` with `modifiers` held (keydown before; afterwards the previously held set is
/// restored, also on failure or cancellation), as Playwright's `ensureModifiers` does.
/// `ControlOrMeta` is resolved by the engine.
pub(super) async fn with_modifiers<T>(
    page: &std::sync::Arc<dyn playright_engine::EnginePage>,
    modifiers: &[String],
    action: impl std::future::Future<Output = Result<T, EngineError>>,
) -> Result<T, EngineError> {
    if modifiers.is_empty() {
        return action.await;
    }
    // Unknown names fail before any key is pressed.
    playright_engine::resolve_modifiers(modifiers)?;
    let previous = page.held_modifiers().await;
    let mut restore = ModifierRestore { page: page.clone(), previous: previous.clone(), armed: true };
    // A partial press must not stay held: on error the guard puts the previous set back.
    page.set_modifiers(modifiers).await?;
    let result = action.await;
    restore.armed = false;
    let release = page.set_modifiers(&previous).await;
    let value = result?;
    release?;
    Ok(value)
}
