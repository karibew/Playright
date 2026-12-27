//! Engine-agnostic helpers shared across `playright-cdp` and `playright-webkit`.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use playright_protocol::{
    ErrorCode, LocatorAssertionKind, LocatorChain, LocatorQueryKind, PageAssertionKind,
};
use serde_json::{json, Value};

use crate::dom_js::{
    build_set_content_js, build_wait_for_raf_js, CAPTURE_PAGE_STATE_JS, EXTRACT_OVERLAY_JS,
    SET_CONTENT_TIMEOUT_MARKER,
};
use crate::locator_js::{
    build_assert_locator_js, build_assert_page_once_js, build_bounding_boxes_js,
    build_query_locator_js, build_resolve_strict_locator_sync_js,
};
use crate::{
    ActionPointResult, AssertionOutcome, ElementBoundingBox, EngineError, EnginePage,
    FormFieldDraft, LocatorMode, OriginStorageSnapshot, ScrollSnapshot,
};

/// Parses `(width, height)` from a PNG IHDR chunk without decoding pixels.
pub fn parse_png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() >= 24 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" && &bytes[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    None
}

/// Parses `(width, height)` from a WebP (`RIFF....WEBP`) container header (`VP8X`, `VP8L`, or
/// `VP8 `) without decoding pixels.
pub fn parse_webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 30 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    let chunk = &bytes[12..16];
    match chunk {
        // Extended WebP (`VP8X`): 24-bit LE (width - 1) at offset 24, (height - 1) at offset 27.
        b"VP8X" => {
            let w = 1 + (u32::from(bytes[24])
                | (u32::from(bytes[25]) << 8)
                | (u32::from(bytes[26]) << 16));
            let h = 1 + (u32::from(bytes[27])
                | (u32::from(bytes[28]) << 8)
                | (u32::from(bytes[29]) << 16));
            Some((w, h))
        }
        // Lossless WebP (`VP8L`): signature byte 0x2f at offset 20, followed by 14-bit w-1, 14-bit h-1.
        b"VP8L" if bytes[20] == 0x2f => {
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let w = (bits & 0x3fff) + 1;
            let h = ((bits >> 14) & 0x3fff) + 1;
            Some((w, h))
        }
        // Lossy WebP (`VP8 `): keyframe start code 0x9d 0x01 0x2a at offset 23..26, 14-bit LE dims at 26..30.
        b"VP8 " if bytes[23] == 0x9d && bytes[24] == 0x01 && bytes[25] == 0x2a => {
            let w = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3fff);
            let h = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3fff);
            (w > 0 && h > 0).then_some((w, h))
        }
        _ => None,
    }
}

/// Shared CSS media emulation state used by both Chromium (`Emulation.setEmulatedMedia`)
/// and WebKit (`media_emulation_shim.js`).
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct MediaEmulationState {
    pub media: Option<String>,
    pub color_scheme: Option<String>,
    pub reduced_motion: Option<String>,
    pub forced_colors: Option<String>,
    pub contrast: Option<String>,
}

impl MediaEmulationState {
    /// Applies partial updates where `None` leaves a dimension unchanged and `Some("null")`
    /// clears it back to browser default.
    pub fn apply(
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

    pub fn is_active(&self) -> bool {
        self.media.is_some()
            || self.color_scheme.is_some()
            || self.reduced_motion.is_some()
            || self.forced_colors.is_some()
            || self.contrast.is_some()
    }

    pub fn has_css_feature_overrides(&self) -> bool {
        self.reduced_motion.is_some() || self.forced_colors.is_some() || self.contrast.is_some()
    }

    pub fn cdp_params(&self) -> Value {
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

/// Thread-safe single-entry cache for compiled settle ignore-pattern matchers (`GlobSet`),
/// eliminating per-tick recompilation when `ignore_patterns` is unchanged across settle ticks.
pub struct CachedPatternMatcher<T> {
    inner: Mutex<Option<(Vec<String>, T)>>,
}

impl<T> Default for CachedPatternMatcher<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> CachedPatternMatcher<T> {
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }

    /// Runs `use_matcher` with the cached compiled matcher for `patterns`, compiling via `build`
    /// only when `patterns` differs from the cached list.
    pub fn with_matcher<R>(
        &self,
        patterns: &[String],
        build: impl FnOnce(&[String]) -> T,
        use_matcher: impl FnOnce(&T) -> R,
    ) -> R {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let needs_rebuild = match guard.as_ref() {
            Some((cached, _)) => cached.as_slice() != patterns,
            None => true,
        };
        if needs_rebuild {
            *guard = Some((patterns.to_vec(), build(patterns)));
        }
        let (_, matcher) = guard.as_ref().expect("just populated");
        use_matcher(matcher)
    }

    /// Returns a cloned copy of the cached compiled matcher (e.g. `Arc<GlobSet>`) so callers
    /// can hold it across `.await` points without holding the sync mutex.
    pub fn get_or_build(&self, patterns: &[String], build: impl FnOnce(&[String]) -> T) -> T
    where
        T: Clone,
    {
        self.with_matcher(patterns, build, Clone::clone)
    }
}

/// Shared `EnginePage::capture_page_state` implementation backed by `eval_internal_json`.
pub async fn capture_page_state_via_page<P: EnginePage + ?Sized>(
    page: &P,
) -> Result<(Vec<OriginStorageSnapshot>, ScrollSnapshot, Vec<FormFieldDraft>, bool), EngineError> {
    let val = page.eval_internal_json(CAPTURE_PAGE_STATE_JS, false).await?;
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

/// Shared `EnginePage::extract_framework_overlay` implementation backed by `eval_internal_json`.
pub async fn extract_framework_overlay_via_page<P: EnginePage + ?Sized>(
    page: &P,
) -> Result<Option<(String, String)>, EngineError> {
    let val = page.eval_internal_json(EXTRACT_OVERLAY_JS, false).await?;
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

/// Shared `EnginePage::locator_bounding_boxes` implementation backed by `eval_internal_json`.
pub async fn locator_bounding_boxes_via_page<P: EnginePage + ?Sized>(
    page: &P,
    chains: &[LocatorChain],
) -> Result<Vec<Option<ElementBoundingBox>>, EngineError> {
    if chains.is_empty() {
        return Ok(Vec::new());
    }
    let script = build_bounding_boxes_js(chains);
    let val = page.eval_internal_json(&script, false).await?;
    let boxes: Vec<Option<ElementBoundingBox>> =
        serde_json::from_value(val).unwrap_or_else(|_| vec![None; chains.len()]);
    Ok(boxes)
}

/// Shared `EnginePage::wait_for_raf` helper handling both JS-enabled and JS-disabled pages.
pub async fn wait_for_raf_via_page<P: EnginePage + ?Sized>(
    page: &P,
    javascript_enabled: bool,
    count: u8,
) -> Result<(), EngineError> {
    if !javascript_enabled {
        tokio::time::sleep(Duration::from_millis((count as u64 * 16).max(16))).await;
        return Ok(());
    }
    let js = build_wait_for_raf_js(count);
    let _ = page.eval_internal_json(&js, true).await?;
    Ok(())
}

/// Shared `page.setContent(html, wait_until, timeout_ms)` driver for both CDP and WebKit.
pub async fn set_content_via_eval<FEval, FutEval, FReady, FutReady>(
    javascript_enabled: bool,
    html: &str,
    wait_until: &str,
    timeout_ms: u64,
    mut eval_page_with_timeout: FEval,
    mut eval_ready_state: FReady,
) -> Result<(), EngineError>
where
    FEval: FnMut(String, u64) -> FutEval,
    FutEval: Future<Output = Result<Value, EngineError>>,
    FReady: FnMut() -> FutReady,
    FutReady: Future<Output = Result<Value, EngineError>>,
{
    let effective_timeout = if timeout_ms == 0 { 300_000 } else { timeout_ms };
    if !javascript_enabled {
        let script = build_set_content_js(html, "commit", 0);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(effective_timeout);
        eval_page_with_timeout(script, effective_timeout.saturating_add(500)).await?;
        if wait_until != "commit" {
            loop {
                if let Ok(rs) = eval_ready_state().await {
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

    let script = build_set_content_js(html, wait_until, timeout_ms);
    let outer_ms = effective_timeout.saturating_add(500);
    let res = tokio::time::timeout(
        Duration::from_millis(outer_ms),
        eval_page_with_timeout(script, outer_ms),
    )
    .await;
    match res {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(err)) => {
            let msg = err.to_string();
            if msg.contains(SET_CONTENT_TIMEOUT_MARKER)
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

/// Formats a `strict_violation` JSON payload from `locator_js` into an `EngineError`.
pub fn strict_violation_error(val: &Value) -> EngineError {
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
    EngineError::coded(
        ErrorCode::StrictModeViolation,
        format!("strict mode violation: locator matched {count} elements ({previews})"),
        false,
    )
}

/// Parses a `resolve_strict_locator` JSON payload into [`ActionPointResult`], invoking
/// `fetch_backend_node_id` only when the status is `"ready"`.
pub async fn parse_strict_locator_action_value<F, Fut>(
    val: &Value,
    fetch_backend_node_id: F,
) -> Result<ActionPointResult, EngineError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Option<i64>>,
{
    match val["status"].as_str().unwrap_or("not_found") {
        "ready" => Ok(ActionPointResult::Ready {
            x: val["x"].as_f64().unwrap_or(0.0),
            y: val["y"].as_f64().unwrap_or(0.0),
            backend_node_id: fetch_backend_node_id().await,
        }),
        "strict_violation" => Err(strict_violation_error(val)),
        "not_visible" => Ok(ActionPointResult::NotVisible),
        "disabled" => Ok(ActionPointResult::Disabled),
        "obscured" => Ok(ActionPointResult::Obscured {
            blocker: val["blocker"].as_str().unwrap_or("unknown").to_string(),
        }),
        _ => Ok(ActionPointResult::NotFound),
    }
}

/// Shared JS-disabled polling loop for `resolve_strict_locator_for_action`.
pub async fn poll_strict_locator_js_disabled<FEval, FutEval>(
    chain: &LocatorChain,
    mode: LocatorMode,
    timeout_ms: u64,
    is_nav_interrupted: fn(&EngineError) -> bool,
    mut eval_internal: FEval,
) -> Result<Option<Value>, EngineError>
where
    FEval: FnMut(String) -> FutEval,
    FutEval: Future<Output = Result<Value, EngineError>>,
{
    let script = build_resolve_strict_locator_sync_js(chain, mode);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut last_val = json!({ "status": "not_found" });
    loop {
        match eval_internal(script.clone()).await {
            Ok(v) => {
                let st = v["status"].as_str().unwrap_or("not_found");
                if st == "ready" || st == "strict_violation" || timeout_ms == 0 {
                    return Ok(Some(v));
                }
                last_val = v;
            }
            Err(err) if is_nav_interrupted(&err) => {
                if tokio::time::Instant::now() >= deadline {
                    return Ok(None);
                }
            }
            Err(err) => return Err(err),
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(Some(last_val));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Shared fallback when a `query_locator` evaluation is interrupted by a navigation at deadline.
pub fn locator_query_nav_interrupted(
    query: &LocatorQueryKind,
    err: EngineError,
) -> Result<Value, EngineError> {
    match query {
        LocatorQueryKind::Count => Ok(json!(0)),
        LocatorQueryKind::IsVisible
        | LocatorQueryKind::IsEnabled
        | LocatorQueryKind::IsChecked => Ok(Value::Bool(false)),
        _ => Err(EngineError::coded(
            ErrorCode::ElementNotFound,
            format!("locator query interrupted across navigation: {err}"),
            true,
        )),
    }
}

/// Shared post-processing of `build_query_locator_js` JSON responses.
pub fn parse_locator_query_value(
    query: &LocatorQueryKind,
    val: Value,
) -> Result<Value, EngineError> {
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
        return Err(strict_violation_error(&val));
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

/// Shared JS-disabled polling loop for `query_locator`.
pub async fn poll_query_locator_js_disabled<FEval, FutEval>(
    chain: Option<&LocatorChain>,
    query: &LocatorQueryKind,
    timeout_ms: u64,
    is_nav_interrupted: fn(&EngineError) -> bool,
    mut eval_script: FEval,
) -> Result<Value, EngineError>
where
    FEval: FnMut(String) -> FutEval,
    FutEval: Future<Output = Result<Value, EngineError>>,
{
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
        match eval_script(script.clone()).await {
            Ok(v) => {
                if immediate_only
                    || v["ok"].as_bool().unwrap_or(false)
                    || v["strict_violation"].as_bool().unwrap_or(false)
                    || timeout_ms == 0
                {
                    return Ok(v);
                }
                last_val = v;
            }
            Err(err) if is_nav_interrupted(&err) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(err);
                }
            }
            Err(err) => return Err(err),
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(last_val);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Parses an assertion JSON object from `locator_js` into [`AssertionOutcome`].
pub fn parse_assertion_outcome(val: &Value) -> AssertionOutcome {
    AssertionOutcome {
        passed: val["passed"].as_bool().unwrap_or(false),
        strict_violation: val["strict_violation"].as_bool().unwrap_or(false),
        message: val["message"]
            .as_str()
            .unwrap_or("assertion failed")
            .to_string(),
        expected: val["expected"].as_str().map(ToString::to_string),
        actual: val["actual"].as_str().map(ToString::to_string),
    }
}

/// Shared JS-disabled polling loop for `eval_locator_assertion`.
pub async fn poll_locator_assertion_js_disabled<FEval, FutEval>(
    chain: &LocatorChain,
    assertion: &LocatorAssertionKind,
    negate: bool,
    timeout_ms: u64,
    is_nav_interrupted: fn(&EngineError) -> bool,
    mut eval_internal: FEval,
) -> Result<AssertionOutcome, EngineError>
where
    FEval: FnMut(String) -> FutEval,
    FutEval: Future<Output = Result<Value, EngineError>>,
{
    let script = build_assert_locator_js(chain, assertion, negate, 0);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut last_val = json!({ "passed": false, "message": "assertion failed" });
    loop {
        match eval_internal(script.clone()).await {
            Ok(v) => {
                if v["passed"].as_bool().unwrap_or(false)
                    || v["fatal"].as_bool().unwrap_or(false)
                    || timeout_ms == 0
                {
                    return Ok(parse_assertion_outcome(&v));
                }
                last_val = v;
            }
            Err(err) if is_nav_interrupted(&err) => {
                if tokio::time::Instant::now() >= deadline {
                    return Ok(AssertionOutcome {
                        passed: false,
                        strict_violation: false,
                        message: format!("locator assertion timed out across navigation: {err}"),
                        expected: None,
                        actual: None,
                    });
                }
            }
            Err(err) => return Err(err),
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(parse_assertion_outcome(&last_val));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Shared `eval_page_assertion` polling loop for both Chromium and WebKit.
///
/// `check_blank_loading(rs_is_loading)` returns `Ok(true)` if an empty/`about:blank` page is still
/// loading its initial document (WebKit consults `WKWebView.isLoading`; Chromium uses `rs_is_loading`).
/// `fallback_actual()` optionally fetches the current URL/title if every eval errored before deadline.
pub async fn eval_page_assertion_loop<FEval, FutEval, FBlank, FutBlank, FFallback, FutFallback>(
    assertion: &PageAssertionKind,
    negate: bool,
    timeout_ms: u64,
    mut eval_once: FEval,
    mut check_blank_loading: FBlank,
    mut fallback_actual: FFallback,
) -> Result<AssertionOutcome, EngineError>
where
    FEval: FnMut(String) -> FutEval,
    FutEval: Future<Output = Result<Value, EngineError>>,
    FBlank: FnMut(bool) -> FutBlank,
    FutBlank: Future<Output = Result<bool, EngineError>>,
    FFallback: FnMut() -> FutFallback,
    FutFallback: Future<Output = Option<String>>,
{
    let script = build_assert_page_once_js(assertion, negate);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut last_outcome: Option<AssertionOutcome> = None;
    let mut last_actual: Option<String> = None;
    let is_title_assert = matches!(assertion, PageAssertionKind::ToHaveTitle { .. });

    loop {
        match eval_once(script.clone()).await {
            Ok(val) => {
                let mut outcome = parse_assertion_outcome(&val);
                outcome.strict_violation = false;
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
                        check_blank_loading(rs == "loading").await?
                    } else {
                        false
                    };
                    let title_loading = is_title_assert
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
                    let actual = match last_actual {
                        Some(a) => Some(a),
                        None => fallback_actual().await,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn parses_png_and_webp_header_dimensions() {
        // Minimal 24-byte PNG signature + IHDR for 1280x800
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&1280u32.to_be_bytes());
        png.extend_from_slice(&800u32.to_be_bytes());
        assert_eq!(parse_png_dimensions(&png), Some((1280, 800)));
        assert_eq!(parse_png_dimensions(b"not a png"), None);

        // VP8X WebP header for 1920x1080
        let mut vp8x = vec![0u8; 30];
        vp8x[0..4].copy_from_slice(b"RIFF");
        vp8x[8..12].copy_from_slice(b"WEBP");
        vp8x[12..16].copy_from_slice(b"VP8X");
        let w1 = 1920u32 - 1;
        let h1 = 1080u32 - 1;
        vp8x[24..27].copy_from_slice(&w1.to_le_bytes()[..3]);
        vp8x[27..30].copy_from_slice(&h1.to_le_bytes()[..3]);
        assert_eq!(parse_webp_dimensions(&vp8x), Some((1920, 1080)));

        // VP8L WebP header for 640x480
        let mut vp8l = vec![0u8; 30];
        vp8l[0..4].copy_from_slice(b"RIFF");
        vp8l[8..12].copy_from_slice(b"WEBP");
        vp8l[12..16].copy_from_slice(b"VP8L");
        vp8l[20] = 0x2f;
        let bits = (640u32 - 1) | ((480u32 - 1) << 14);
        vp8l[21..25].copy_from_slice(&bits.to_le_bytes());
        assert_eq!(parse_webp_dimensions(&vp8l), Some((640, 480)));

        // VP8 (lossy) WebP header for 1280x720
        let mut vp8 = vec![0u8; 30];
        vp8[0..4].copy_from_slice(b"RIFF");
        vp8[8..12].copy_from_slice(b"WEBP");
        vp8[12..16].copy_from_slice(b"VP8 ");
        vp8[23] = 0x9d;
        vp8[24] = 0x01;
        vp8[25] = 0x2a;
        vp8[26..28].copy_from_slice(&1280u16.to_le_bytes());
        vp8[28..30].copy_from_slice(&720u16.to_le_bytes());
        assert_eq!(parse_webp_dimensions(&vp8), Some((1280, 720)));
    }

    #[test]
    fn cached_pattern_matcher_recompiles_only_on_change() {
        let cache = CachedPatternMatcher::new();
        let builds = AtomicUsize::new(0);
        let p1 = vec!["*://sentry.io/*".to_string(), "*/_next/*".to_string()];
        let p2 = vec!["*://posthog.com/*".to_string()];

        let a = cache.get_or_build(&p1, |p| {
            builds.fetch_add(1, Ordering::Relaxed);
            p.len()
        });
        let b = cache.get_or_build(&p1, |p| {
            builds.fetch_add(1, Ordering::Relaxed);
            p.len()
        });
        assert_eq!((a, b), (2, 2));
        assert_eq!(builds.load(Ordering::Relaxed), 1);

        let c = cache.get_or_build(&p2, |p| {
            builds.fetch_add(1, Ordering::Relaxed);
            p.len()
        });
        assert_eq!(c, 1);
        assert_eq!(builds.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn media_emulation_state_applies_and_resets() {
        let mut st = MediaEmulationState::default();
        assert!(!st.is_active());
        st.apply(Some("print"), Some("dark"), Some("reduce"), None, None);
        assert!(st.is_active());
        assert!(st.has_css_feature_overrides());
        assert_eq!(st.media.as_deref(), Some("print"));
        assert_eq!(st.color_scheme.as_deref(), Some("dark"));
        st.apply(Some("null"), None, Some("null"), None, None);
        assert_eq!(st.media, None);
        assert_eq!(st.color_scheme.as_deref(), Some("dark"));
        assert!(!st.has_css_feature_overrides());
    }
}
