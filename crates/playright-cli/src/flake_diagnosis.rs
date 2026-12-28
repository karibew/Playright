//! Heuristic flake and failure diagnosis for `TestResultEvent` failure capsules (#130).
//!
//! Analyzes error messages, locator metadata, near-matches, retry counts, duration, and
//! telemetry events (`http_failure`, `request_failed`, `request_started`, `console_error`,
//! `uncaught_error`, `framework_error_overlay`, `frame_navigated`, `frame_detached`) to
//! classify the most likely root cause into a structured `FlakeDiagnosis`.

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::format::redact_url_secrets;
use crate::test_runner::TestResultEvent;

/// Upper bound on `error_message` bytes inspected during diagnosis to bound CPU/memory
/// on very large DOM/JSON error dumps.
const MAX_ERROR_INSPECT_BYTES: usize = 32 * 1024;
/// Upper bound on characters compared by `string_similarity` to keep Levenshtein O(1)-bounded.
const MAX_SIMILARITY_CHARS: usize = 256;

/// Root-cause category for a failed or flaky test result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum FlakeCategory {
    Network,
    LateNavigation,
    AnimationOrStability,
    LocatorDrift,
    ConsoleRuntimeError,
    TimeoutRace,
    AssertionRace,
    Unknown,
}

impl FlakeCategory {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::LateNavigation => "late-navigation",
            Self::AnimationOrStability => "animation-or-stability",
            Self::LocatorDrift => "locator-drift",
            Self::ConsoleRuntimeError => "console-runtime-error",
            Self::TimeoutRace => "timeout-race",
            Self::AssertionRace => "assertion-race",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for FlakeCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured diagnosis attached to failed or flaky test results.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FlakeDiagnosis {
    pub(crate) category: FlakeCategory,
    pub(crate) confidence: f32,
    pub(crate) summary: String,
    pub(crate) evidence: Vec<String>,
    pub(crate) suggestion: String,
}

impl FlakeDiagnosis {
    /// Confidence as an integer percentage (`0..=100`).
    pub(crate) fn confidence_pct(&self) -> u8 {
        (self.confidence.clamp(0.0, 1.0) * 100.0).round() as u8
    }

    /// Single-line compact representation for terminal, list, and agent reporters.
    pub(crate) fn compact_line(&self) -> String {
        format!(
            "Diagnosis [{}, {}%]: {}",
            self.category.as_str(),
            self.confidence_pct(),
            self.summary
        )
    }
}

struct Candidate {
    category: FlakeCategory,
    confidence: f32,
    summary: String,
    evidence: Vec<String>,
    suggestion: String,
}

#[derive(Debug)]
struct HttpFailureInfo {
    status: u16,
    method: String,
    url: String,
    body_preview: Option<String>,
    timestamp_ms: Option<u64>,
}

#[derive(Debug)]
struct RequestFailedInfo {
    method: String,
    url: String,
    error_text: String,
    timestamp_ms: Option<u64>,
}

#[derive(Debug)]
struct PendingRequestInfo {
    method: String,
    url: String,
}

#[derive(Debug)]
struct TelemetrySignals {
    http_failures: Vec<HttpFailureInfo>,
    request_failures: Vec<RequestFailedInfo>,
    pending_requests: Vec<PendingRequestInfo>,
    uncaught_errors: Vec<String>,
    framework_overlays: Vec<(String, String)>,
    console_errors: Vec<String>,
    frame_navigations: Vec<String>,
    frame_detachments: usize,
    last_timestamp_ms: Option<u64>,
}

impl TelemetrySignals {
    fn extract(events: &[serde_json::Value]) -> Self {
        let mut sig = Self {
            http_failures: Vec::new(),
            request_failures: Vec::new(),
            pending_requests: Vec::new(),
            uncaught_errors: Vec::new(),
            framework_overlays: Vec::new(),
            console_errors: Vec::new(),
            frame_navigations: Vec::new(),
            frame_detachments: 0,
            last_timestamp_ms: None,
        };

        let mut started: Vec<(Option<String>, String, String)> = Vec::new();
        let mut completed_ids: HashSet<String> = HashSet::new();
        let mut completed_urls: HashSet<(String, String)> = HashSet::new();

        for ev in events {
            let ts = ev.get("timestamp_ms").and_then(|v| v.as_u64());
            if let Some(t) = ts {
                sig.last_timestamp_ms = Some(sig.last_timestamp_ms.map_or(t, |prev| prev.max(t)));
            }
            let kind = &ev["kind"];
            let kind_type = kind["type"].as_str().unwrap_or("");
            match kind_type {
                "http_failure" => {
                    let status = kind["status"].as_u64().unwrap_or(0) as u16;
                    let method = kind["method"].as_str().unwrap_or("GET").to_string();
                    let url = kind["url"].as_str().unwrap_or("").to_string();
                    let body_preview = kind["body_preview"]
                        .as_str()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    if let Some(id) = kind["request_id"].as_str() {
                        completed_ids.insert(id.to_string());
                    }
                    completed_urls.insert((method.clone(), url.clone()));
                    sig.http_failures.push(HttpFailureInfo {
                        status,
                        method,
                        url,
                        body_preview,
                        timestamp_ms: ts,
                    });
                }
                "request_failed" => {
                    let method = kind["method"].as_str().unwrap_or("GET").to_string();
                    let url = kind["url"].as_str().unwrap_or("").to_string();
                    let error_text = kind["error_text"].as_str().unwrap_or("network error").to_string();
                    if let Some(id) = kind["request_id"].as_str() {
                        completed_ids.insert(id.to_string());
                    }
                    completed_urls.insert((method.clone(), url.clone()));
                    sig.request_failures.push(RequestFailedInfo {
                        method,
                        url,
                        error_text,
                        timestamp_ms: ts,
                    });
                }
                "http_request" => {
                    let method = kind["method"].as_str().unwrap_or("GET").to_string();
                    let url = kind["url"].as_str().unwrap_or("").to_string();
                    if let Some(id) = kind["request_id"].as_str() {
                        completed_ids.insert(id.to_string());
                    }
                    completed_urls.insert((method, url));
                }
                "request_started" => {
                    let method = kind["method"].as_str().unwrap_or("GET").to_string();
                    let url = kind["url"].as_str().unwrap_or("").to_string();
                    let req_id = kind["request_id"].as_str().map(ToString::to_string);
                    started.push((req_id, method, url));
                }
                "uncaught_error" => {
                    let msg = clean_snippet(kind["message"].as_str().unwrap_or(""), 160);
                    if !msg.is_empty() {
                        sig.uncaught_errors.push(msg);
                    }
                }
                "framework_error_overlay" => {
                    let fw = kind["framework"].as_str().unwrap_or("framework").to_string();
                    let msg = clean_snippet(kind["message"].as_str().unwrap_or(""), 160);
                    if !msg.is_empty() {
                        sig.framework_overlays.push((fw, msg));
                    }
                }
                "console_error" => {
                    let msg = clean_snippet(kind["message"].as_str().unwrap_or(""), 160);
                    if !msg.is_empty() {
                        sig.console_errors.push(msg);
                    }
                }
                "frame_navigated" => {
                    let url = kind["url"].as_str().unwrap_or("").trim().to_string();
                    if !url.is_empty() {
                        sig.frame_navigations.push(url);
                    }
                }
                "frame_detached" => {
                    sig.frame_detachments += 1;
                }
                _ => {}
            }
        }

        for (req_id, method, url) in started {
            let done = match req_id {
                Some(ref id) => completed_ids.contains(id),
                None => completed_urls.contains(&(method.clone(), url.clone())),
            };
            if !done && !url.is_empty() && !is_ignorable_asset_url(&url) {
                sig.pending_requests.push(PendingRequestInfo { method, url });
            }
        }

        sig
    }
}

/// Analyzes a `TestResultEvent` and produces a `FlakeDiagnosis` when the test failed or was flaky.
/// Returns `None` for clean passes (`status == "passed" && retry == 0`), skipped, or interrupted tests.
pub(crate) fn diagnose(event: &TestResultEvent) -> Option<FlakeDiagnosis> {
    let is_flaky = event.status == "flaky" || (event.status == "passed" && event.retry > 0);
    let is_failed = event.status == "failed";
    if !is_failed && !is_flaky {
        return None;
    }

    let raw_err = truncate_utf8_bytes(
        event.error_message.as_deref().unwrap_or(""),
        MAX_ERROR_INSPECT_BYTES,
    );
    let clean_err = strip_ansi(raw_err);
    let err_lower = clean_err.to_ascii_lowercase();
    let telemetry = TelemetrySignals::extract(&event.telemetry_events);

    let mut candidates: Vec<Candidate> = Vec::new();

    if let Some(c) = score_network(event, &clean_err, &err_lower, &telemetry) {
        candidates.push(c);
    }
    if let Some(c) = score_console_runtime(&clean_err, &err_lower, &telemetry) {
        candidates.push(c);
    }
    if let Some(c) = score_late_navigation(&clean_err, &err_lower, &telemetry) {
        candidates.push(c);
    }
    if let Some(c) = score_animation_or_stability(event, &err_lower) {
        candidates.push(c);
    }
    if let Some(c) = score_locator_drift(event, &err_lower) {
        candidates.push(c);
    }
    if let Some(c) = score_assertion_race(event, &clean_err, &err_lower) {
        candidates.push(c);
    }
    if let Some(c) = score_timeout_race(event, &clean_err, &err_lower) {
        candidates.push(c);
    }

    candidates.sort_by(|a, b| {
        b.confidence
            .partial_cmp(&a.confidence)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut chosen = if let Some(best) = candidates.into_iter().next() {
        FlakeDiagnosis {
            category: best.category,
            confidence: round_confidence(best.confidence),
            summary: best.summary,
            evidence: best.evidence,
            suggestion: best.suggestion,
        }
    } else if is_flaky {
        let retry_num = event.retry.max(1);
        FlakeDiagnosis {
            category: FlakeCategory::Unknown,
            confidence: 0.50,
            summary: format!(
                "Test was flaky and passed on retry {retry_num} without captured failure telemetry from the earlier attempt."
            ),
            evidence: vec![format!(
                "Passed on retry {retry_num} (duration {}ms)",
                event.duration_ms
            )],
            suggestion: "Enable trace: 'on-first-retry' to capture failure context from the initial failing attempt.".to_string(),
        }
    } else {
        let mut evidence = Vec::new();
        let first_line = first_non_empty_line(&clean_err);
        if !first_line.is_empty() {
            evidence.push(format!("Error: {}", clean_snippet(first_line, 160)));
        }
        if let Some(ref loc) = event.locator {
            evidence.push(format!("Target locator: {loc}"));
        }
        if event.duration_ms > 0 {
            evidence.push(format!("Duration: {}ms", event.duration_ms));
        }
        FlakeDiagnosis {
            category: FlakeCategory::Unknown,
            confidence: 0.40,
            summary: "Test failed without a clear network, locator, timing, or runtime error signature.".to_string(),
            evidence,
            suggestion: "Inspect the failure snapshot, stack trace, and telemetry window, or re-run with tracing enabled to isolate the root cause.".to_string(),
        }
    };

    // Enrich evidence with retry context when retries occurred.
    if is_flaky {
        let retry_num = event.retry.max(1);
        let retry_note = if chosen.category == FlakeCategory::TimeoutRace {
            format!("Passed on retry {retry_num} after initial timeout")
        } else {
            format!("Passed on retry {retry_num}")
        };
        if !chosen.evidence.iter().any(|e| e.starts_with("Passed on retry")) {
            chosen.evidence.push(retry_note);
        }
    } else if event.retry > 0 {
        let label = if event.retry == 1 { "retry" } else { "retries" };
        chosen
            .evidence
            .push(format!("Failed across {} {label}", event.retry));
    }

    // Defense-in-depth: never leak URL credentials or sensitive query params in diagnosis output.
    chosen.summary = redact_url_secrets(&chosen.summary);
    chosen.suggestion = redact_url_secrets(&chosen.suggestion);
    for line in &mut chosen.evidence {
        *line = redact_url_secrets(line);
    }

    Some(chosen)
}

fn score_network(
    event: &TestResultEvent,
    clean_err: &str,
    err_lower: &str,
    telemetry: &TelemetrySignals,
) -> Option<Candidate> {
    let mut score: f32 = 0.0;
    let mut evidence: Vec<String> = Vec::new();
    let mut primary_target: Option<(String, String)> = None;
    let mut primary_status: Option<u16> = None;

    // Prioritize 5xx and non-asset 4xx HTTP failures.
    let significant_http: Vec<&HttpFailureInfo> = telemetry
        .http_failures
        .iter()
        .filter(|h| h.status >= 500 || !is_ignorable_asset_url(&h.url))
        .collect();

    for h in &significant_http {
        let path = display_url_path(&h.url);
        let delta_note = match (h.timestamp_ms, telemetry.last_timestamp_ms) {
            (Some(ts), Some(last)) if last > ts => format!(" ({}ms before failure)", last - ts),
            _ => String::new(),
        };
        let mut line = format!("HTTP {} on {} {}{}", h.status, h.method, path, delta_note);
        if let Some(ref preview) = h.body_preview {
            let short = clean_snippet(preview, 80);
            if !short.is_empty() {
                line.push_str(&format!(" -> {short}"));
            }
        }
        evidence.push(line);

        let item_score = if h.status >= 500 || h.status == 429 || h.status == 408 {
            0.92
        } else if h.status >= 400 {
            0.78
        } else {
            0.65
        };
        if item_score > score {
            score = item_score;
            primary_target = Some((h.method.clone(), path));
            primary_status = Some(h.status);
        }
    }

    for rf in &telemetry.request_failures {
        if is_ignorable_asset_url(&rf.url) {
            continue;
        }
        let path = display_url_path(&rf.url);
        let delta_note = match (rf.timestamp_ms, telemetry.last_timestamp_ms) {
            (Some(ts), Some(last)) if last > ts => format!(" ({}ms before failure)", last - ts),
            _ => String::new(),
        };
        evidence.push(format!(
            "Network request failed: {} {} ({}){}",
            rf.method, path, rf.error_text, delta_note
        ));
        if 0.89 > score {
            score = 0.89;
            primary_target = Some((rf.method.clone(), path));
        }
    }

    if !telemetry.pending_requests.is_empty() {
        for p in telemetry.pending_requests.iter().take(2) {
            evidence.push(format!(
                "In-flight request still pending at failure: {} {}",
                p.method,
                display_url_path(&p.url)
            ));
        }
        if score == 0.0 && (err_lower.contains("timeout") || err_lower.contains("timed out")) {
            score = 0.74;
            let first = &telemetry.pending_requests[0];
            primary_target = Some((first.method.clone(), display_url_path(&first.url)));
        }
    }

    let err_has_network = contains_any(
        err_lower,
        &[
            "err_connection_refused",
            "err_name_not_resolved",
            "err_connection_reset",
            "err_timed_out",
            "err_internet_disconnected",
            "err_failed",
            "econnrefused",
            "econnreset",
            "enotfound",
            "etimedout",
            "fetch failed",
            "network error",
            "http 500",
            "http 502",
            "http 503",
            "http 504",
            "status 500",
            "status 502",
            "status 503",
            "status 504",
            "status 429",
        ],
    );
    if err_has_network {
        if evidence.is_empty() {
            let line = first_non_empty_line(clean_err);
            if !line.is_empty() {
                evidence.push(format!("Network error in failure message: {}", clean_snippet(line, 140)));
            }
        }
        score = score.max(0.84);
    }

    if score <= 0.0 {
        return None;
    }

    if event.retry > 0 {
        score = (score + 0.03).min(0.98);
    }

    let summary = match (&primary_target, primary_status) {
        (Some((method, path)), Some(status)) => {
            format!("Network request {method} {path} returned HTTP {status} before the test failed.")
        }
        (Some((method, path)), None) => {
            format!("Network request {method} {path} failed or remained unresolved during the test.")
        }
        (None, _) => "A network or backend request failure occurred during the test.".to_string(),
    };

    let suggestion = match primary_target {
        Some((method, path)) => {
            format!("Wait for {method} {path} response or stub it deterministically via page.route().")
        }
        None => "Stub unstable network endpoints with page.route() or wait for API responses before asserting.".to_string(),
    };

    evidence.truncate(4);
    Some(Candidate {
        category: FlakeCategory::Network,
        confidence: score,
        summary,
        evidence,
        suggestion,
    })
}

fn score_console_runtime(
    clean_err: &str,
    err_lower: &str,
    telemetry: &TelemetrySignals,
) -> Option<Candidate> {
    let mut score: f32 = 0.0;
    let mut evidence: Vec<String> = Vec::new();
    let mut primary_msg: Option<String> = None;

    for (fw, msg) in &telemetry.framework_overlays {
        evidence.push(format!("Framework error overlay ({fw}): {msg}"));
        if 0.93 > score {
            score = 0.93;
            primary_msg = Some(msg.clone());
        }
    }

    for msg in &telemetry.uncaught_errors {
        evidence.push(format!("Uncaught page error: {msg}"));
        if 0.91 > score {
            score = 0.91;
            primary_msg = Some(msg.clone());
        }
    }

    for msg in &telemetry.console_errors {
        let lower = msg.to_ascii_lowercase();
        // Browser-logged HTTP 4xx/5xx console noise belongs to `network`, not JS runtime.
        if lower.contains("failed to load resource")
            && (!telemetry.http_failures.is_empty() || !telemetry.request_failures.is_empty())
        {
            continue;
        }
        evidence.push(format!("Console error: {msg}"));
        let is_js_exception = contains_any(
            &lower,
            &[
                "typeerror",
                "referenceerror",
                "syntaxerror",
                "rangeerror",
                "uncaught",
                "cannot read properties",
                "is not a function",
                "is not defined",
                "chunkloaderror",
                "hydration",
            ],
        );
        let item_score = if is_js_exception { 0.87 } else { 0.72 };
        if item_score > score {
            score = item_score;
            primary_msg = Some(msg.clone());
        }
    }

    let err_is_eval_runtime = contains_any(
        err_lower,
        &[
            "scriptevaluationerror",
            "evaluation failed",
            "uncaught typeerror",
            "uncaught referenceerror",
            "uncaught syntaxerror",
            "cannot read properties of undefined",
            "cannot read properties of null",
            "hydration failed",
        ],
    );
    if err_is_eval_runtime {
        let line = first_non_empty_line(clean_err);
        if evidence.is_empty() && !line.is_empty() {
            let short = clean_snippet(line, 150);
            primary_msg = Some(short.clone());
            evidence.push(format!("Runtime exception: {short}"));
        }
        score = score.max(0.86);
    }

    if score <= 0.0 {
        return None;
    }

    let summary = match primary_msg {
        Some(ref msg) => format!("Page emitted a JavaScript runtime error: {}", clean_snippet(msg, 96)),
        None => "Page emitted a console or uncaught JavaScript runtime error before failure.".to_string(),
    };

    evidence.truncate(4);
    Some(Candidate {
        category: FlakeCategory::ConsoleRuntimeError,
        confidence: score,
        summary,
        evidence,
        suggestion: "Fix the runtime exception in application code or guard against uninitialized state during rendering.".to_string(),
    })
}

fn score_late_navigation(
    clean_err: &str,
    err_lower: &str,
    telemetry: &TelemetrySignals,
) -> Option<Candidate> {
    let mut score: f32 = 0.0;
    let mut evidence: Vec<String> = Vec::new();

    let detached_or_context = contains_any(
        err_lower,
        &[
            "execution context was destroyed",
            "cannot find context with specified id",
            "frame was detached",
            "frame detached",
            "element detached",
            "element is not attached to the dom",
            "detached from the dom",
            "node is detached",
            "rebuilt by navigation",
            "stale ref",
            "navigation interrupted",
            "navigating to",
        ],
    );
    if detached_or_context {
        evidence.push("Element detached or execution context destroyed during navigation".to_string());
        score = score.max(0.91);
    }

    let nav_timeout = contains_any(
        err_lower,
        &[
            "navigationtimeout",
            "navigation timeout",
            "navigation failed",
            "waiting for navigation",
        ],
    );
    if nav_timeout {
        let line = first_non_empty_line(clean_err);
        if !line.is_empty() {
            evidence.push(format!("Navigation error: {}", clean_snippet(line, 140)));
        }
        score = score.max(0.85);
    }

    if !telemetry.frame_navigations.is_empty() {
        if let Some(last_url) = telemetry.frame_navigations.last() {
            evidence.push(format!("Frame navigated to {} near failure", display_url_path(last_url)));
        }
        let has_action_or_timeout = contains_any(
            err_lower,
            &["timeout", "timed out", "not found", "matched 0", "stale", "closed"],
        );
        if has_action_or_timeout {
            score = score.max(0.83);
        } else if score > 0.0 {
            score = (score + 0.03).min(0.96);
        }
    }

    if telemetry.frame_detachments > 0 {
        evidence.push(format!(
            "{} frame detachment(s) recorded before failure",
            telemetry.frame_detachments
        ));
        if score > 0.0 {
            score = (score + 0.03).min(0.96);
        } else if contains_any(err_lower, &["timeout", "not found", "matched 0", "detached"]) {
            score = 0.80;
        }
    }

    if score <= 0.0 {
        return None;
    }

    evidence.truncate(4);
    Some(Candidate {
        category: FlakeCategory::LateNavigation,
        confidence: score,
        summary: "A late navigation or frame detachment invalidated the page context mid-action.".to_string(),
        evidence,
        suggestion: "Await page.waitForURL() or page.waitForLoadState() before interacting with elements after a navigation trigger.".to_string(),
    })
}

fn score_animation_or_stability(event: &TestResultEvent, err_lower: &str) -> Option<Candidate> {
    let mut score: f32 = 0.0;
    let mut evidence: Vec<String> = Vec::new();

    let is_unstable = contains_any(
        err_lower,
        &[
            "not stable",
            "elementnotstable",
            "layout shift",
            "animating",
            "animation",
            "transition",
        ],
    );
    if is_unstable {
        evidence.push("Element failed stability check (moving or animating)".to_string());
        score = score.max(0.89);
    }

    let is_obscured = contains_any(
        err_lower,
        &[
            "obscured",
            "elementobscured",
            "intercepts pointer events",
            "kept receiving the clicks",
            "another element would receive the click",
            "not receiving pointer events",
        ],
    );
    if is_obscured {
        evidence.push("Target element was obscured or click was intercepted by an overlapping element".to_string());
        score = score.max(0.90);
    }

    let is_viewport = contains_any(
        err_lower,
        &["outside of the viewport", "not in viewport", "zero bounding box"],
    );
    if is_viewport {
        evidence.push("Target element was outside the viewport or had no stable bounding box".to_string());
        score = score.max(0.82);
    }

    if score <= 0.0 {
        return None;
    }

    if let Some(ref loc) = event.locator {
        evidence.push(format!("Target locator: {loc}"));
    }

    let summary = if is_obscured {
        "Action failed because an overlapping element or overlay intercepted pointer events.".to_string()
    } else {
        "Element was still animating, moving, or unstable when the action was attempted.".to_string()
    };

    Some(Candidate {
        category: FlakeCategory::AnimationOrStability,
        confidence: score,
        summary,
        evidence,
        suggestion: "Wait for animations or overlays to settle (e.g. expect(locator).toBeVisible() or expect(overlay).toBeHidden()) before interacting.".to_string(),
    })
}

fn score_locator_drift(event: &TestResultEvent, err_lower: &str) -> Option<Candidate> {
    let mut score: f32 = 0.0;
    let mut evidence: Vec<String> = Vec::new();

    let near_matches = event.near_matches.as_deref().unwrap_or(&[]);
    let mut best_near: Option<(&str, &str, Option<u8>)> = None;

    if !near_matches.is_empty() {
        let query_hint = event
            .locator
            .as_deref()
            .map(extract_locator_label)
            .unwrap_or_default();
        for m in near_matches.iter().take(3) {
            let sim = if !query_hint.is_empty() && !m.name.is_empty() {
                Some((string_similarity(&query_hint, &m.name) * 100.0).round() as u8)
            } else {
                None
            };
            match sim {
                Some(pct) => evidence.push(format!(
                    "Near-match found: [{}] \"{}\" ({pct}% similarity)",
                    m.role, m.name
                )),
                None => evidence.push(format!("Near-match found: [{}] \"{}\"", m.role, m.name)),
            }
            if best_near.is_none()
                || sim.unwrap_or(0) > best_near.and_then(|b| b.2).unwrap_or(0)
            {
                best_near = Some((&m.role, &m.name, sim));
            }
        }
        score = score.max(0.91);
    }

    let is_strict = contains_any(
        err_lower,
        &[
            "strict mode violation",
            "strictmodeviolation",
            "resolved to 2 elements",
            "resolved to 3 elements",
            "matched 2 elements",
            "matched 3 elements",
        ],
    ) || has_ambiguous_element_count(err_lower);
    if is_strict {
        if let Some(ref loc) = event.locator {
            evidence.push(format!("Strict mode violation on locator: {loc}"));
        } else {
            evidence.push("Locator matched multiple elements (strict mode violation)".to_string());
        }
        score = score.max(0.88);
    }

    let is_not_found = contains_any(
        err_lower,
        &[
            "matched 0 elements",
            "resolved to 0 elements",
            "elementnotfound",
            "element not found",
            "no element matches",
            "unable to locate",
            "waiting for locator",
        ],
    );
    if is_not_found {
        if let Some(ref loc) = event.locator {
            evidence.push(format!("Locator matched 0 elements: {loc}"));
        } else {
            evidence.push("Locator matched 0 elements on the page".to_string());
        }
        score = score.max(0.84);
    }

    if score <= 0.0 {
        return None;
    }

    let summary = if is_strict {
        "Locator matched multiple elements due to a strict mode violation.".to_string()
    } else if let Some((role, name, _)) = best_near {
        format!(
            "Locator no longer matched the DOM; a similar [{role}] \"{name}\" element exists on the page."
        )
    } else {
        "Locator could not find the target element in the current DOM.".to_string()
    };

    let suggestion = if is_strict {
        "Narrow the locator with .first(), exact: true, or a parent container so it resolves to a single element.".to_string()
    } else if let Some((role, name, _)) = best_near {
        format!(
            "Update the locator to match the current UI element (e.g. getByRole('{role}', {{ name: '{name}' }})) or use a stable data-testid."
        )
    } else {
        "Verify the selector against the current DOM or use a resilient role/test-id locator with expect(locator).toBeVisible().".to_string()
    };

    evidence.truncate(4);
    Some(Candidate {
        category: FlakeCategory::LocatorDrift,
        confidence: score,
        summary,
        evidence,
        suggestion,
    })
}

fn score_assertion_race(
    event: &TestResultEvent,
    clean_err: &str,
    err_lower: &str,
) -> Option<Candidate> {
    // Never misclassify syntax, module-load, runtime type/reference, or unsupported-API errors
    // as assertion races (their code frame often contains `expect(`).
    if contains_any(
        err_lower,
        &[
            "syntaxerror",
            "typeerror",
            "referenceerror",
            "err_unsupported_typescript_syntax",
            "failed to load",
            "cannot find module",
            "cannot find package",
            "unsupportedbyengine",
            "is not a function",
            "is not defined",
        ],
    ) {
        return None;
    }

    let mut score: f32 = 0.0;
    let mut evidence: Vec<String> = Vec::new();

    if let Some(ref dp) = event.diff_paths {
        evidence.push(format!(
            "Visual screenshot diff mismatch (actual: {})",
            dp.actual
        ));
        score = score.max(0.84);
    }

    // A plain deterministic mismatch on attempt 0 (without retry or visual diff) is usually a
    // real value/assertion failure, not a race condition: stay quiet rather than misdiagnosing.
    let has_race_signal = event.retry > 0
        || event.diff_paths.is_some()
        || event.status == "flaky";
    if !has_race_signal {
        return None;
    }

    match (&event.expected, &event.actual) {
        (Some(exp), Some(act)) => {
            evidence.push(format!(
                "Expected {} but received {}",
                clean_snippet(exp, 60),
                clean_snippet(act, 60)
            ));
            score = score.max(0.82);
        }
        (Some(exp), None) => {
            evidence.push(format!("Expected: {}", clean_snippet(exp, 80)));
            score = score.max(0.76);
        }
        (None, Some(act)) => {
            evidence.push(format!("Received: {}", clean_snippet(act, 80)));
            score = score.max(0.76);
        }
        (None, None) => {}
    }

    let is_expect_err = contains_any(
        err_lower,
        &[
            "expect(",
            "assertionfailed",
            "assertion failed",
            "tohavetext",
            "tocontaintext",
            "tobevisible",
            "tohaveurl",
            "tohavevalue",
            "tohavecount",
            "tomatchscreenshot",
        ],
    );
    if is_expect_err {
        if evidence.is_empty() {
            let line = first_non_empty_line(clean_err);
            if !line.is_empty() {
                evidence.push(format!("Assertion failed: {}", clean_snippet(line, 140)));
            }
        }
        score = score.max(0.80);
    }

    if score <= 0.0 {
        return None;
    }

    if event.retry > 0 {
        score = (score + 0.04).min(0.92);
    }
    if let Some(ref loc) = event.locator {
        evidence.push(format!("Asserted locator: {loc}"));
    }

    let summary = if event.diff_paths.is_some() {
        "Visual snapshot assertion differed from the baseline image.".to_string()
    } else if event.retry > 0 {
        "Assertion value raced against asynchronous UI state updates.".to_string()
    } else {
        "Assertion failed because the observed state did not match the expected value.".to_string()
    };

    let suggestion = if event.diff_paths.is_some() {
        "Mask dynamic regions or wait for fonts and animations to settle before taking visual snapshots.".to_string()
    } else {
        "Use an auto-retrying web-first assertion (e.g. expect(locator).toHaveText() or expect.poll()) instead of a one-shot check.".to_string()
    };

    evidence.truncate(4);
    Some(Candidate {
        category: FlakeCategory::AssertionRace,
        confidence: score,
        summary,
        evidence,
        suggestion,
    })
}

fn score_timeout_race(
    event: &TestResultEvent,
    clean_err: &str,
    err_lower: &str,
) -> Option<Candidate> {
    let has_timeout = contains_any(
        err_lower,
        &[
            "timeout",
            "timed out",
            "settletimeout",
            "test timeout of",
            "exceeded",
        ],
    );
    if !has_timeout {
        return None;
    }

    let mut score: f32 = 0.78;
    if event.duration_ms >= 25_000 || event.retry > 0 {
        score = 0.83;
    }

    let mut evidence = Vec::new();
    let first_line = first_non_empty_line(clean_err);
    if !first_line.is_empty() {
        evidence.push(format!("Timeout error: {}", clean_snippet(first_line, 140)));
    }
    if event.duration_ms > 0 {
        evidence.push(format!("Elapsed duration: {}ms", event.duration_ms));
    }
    if let Some(ref loc) = event.locator {
        evidence.push(format!("Waiting on locator: {loc}"));
    }

    Some(Candidate {
        category: FlakeCategory::TimeoutRace,
        confidence: score,
        summary: "Test or action exceeded its timeout waiting for an asynchronous condition.".to_string(),
        evidence,
        suggestion: "Wait on an explicit UI or network readiness signal instead of relying on implicit timeouts, and check for stalled async work.".to_string(),
    })
}

fn has_ambiguous_element_count(err_lower: &str) -> bool {
    for prefix in ["locator matched ", "resolved to "] {
        for (idx, _) in err_lower.match_indices(prefix) {
            let rest = &err_lower[idx + prefix.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = digits.parse::<usize>() {
                if n > 1 && rest[digits.len()..].starts_with(" element") {
                    return true;
                }
            }
        }
    }
    false
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

fn is_ignorable_asset_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("favicon.ico")
        || lower.ends_with(".map")
        || lower.contains("apple-touch-icon")
}

fn display_url_path(url: &str) -> String {
    let redacted = redact_url_secrets(url);
    if let Some(scheme_idx) = redacted.find("://") {
        let after_scheme = &redacted[scheme_idx + 3..];
        if let Some(slash_idx) = after_scheme.find('/') {
            let path = &after_scheme[slash_idx..];
            return clean_snippet(path, 96);
        }
    }
    clean_snippet(&redacted, 96)
}

fn first_non_empty_line(s: &str) -> &str {
    s.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("")
}

fn clean_snippet(s: &str, max_chars: usize) -> String {
    let redacted = redact_url_secrets(s);
    let collapsed: String = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

fn round_confidence(c: f32) -> f32 {
    (c.clamp(0.0, 1.0) * 100.0).round() / 100.0
}

use crate::util::strip_ansi;

/// Extracts a human-readable label fragment from a locator string for near-match similarity.
fn extract_locator_label(locator: &str) -> String {
    // Prefer quoted text inside locator descriptions (e.g. `role=button[name="Sign In"]` or `text="Submit"`).
    for quote in ['"', '\''] {
        if let Some(start) = locator.find(quote) {
            let rest = &locator[start + 1..];
            if let Some(end) = rest.find(quote) {
                let inner = rest[..end].trim();
                if !inner.is_empty() {
                    return inner.to_string();
                }
            }
        }
    }
    if let Some(after_eq) = locator.rsplit('=').next() {
        let trimmed = after_eq.trim_matches(|c: char| c == '#' || c == '.' || c.is_whitespace());
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    locator.trim().to_string()
}

/// Normalized Levenshtein similarity in `0.0..=1.0` (case-insensitive, length-capped).
fn string_similarity(a: &str, b: &str) -> f32 {
    let a_chars: Vec<char> = a
        .to_ascii_lowercase()
        .chars()
        .take(MAX_SIMILARITY_CHARS)
        .collect();
    let b_chars: Vec<char> = b
        .to_ascii_lowercase()
        .chars()
        .take(MAX_SIMILARITY_CHARS)
        .collect();
    let max_len = a_chars.len().max(b_chars.len());
    if max_len == 0 {
        return 1.0;
    }
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    let mut curr = vec![0usize; b_chars.len() + 1];
    for (i, &ca) in a_chars.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b_chars.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1)
                .min(curr[j] + 1)
                .min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    let dist = prev[b_chars.len()];
    1.0 - (dist as f32 / max_len as f32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_runner::{DiffPathsMeta, NearMatchMeta};

    fn base_event(status: &str) -> TestResultEvent {
        TestResultEvent {
            event_type: "test_result".to_string(),
            file: "/repo/e2e/sample.spec.ts".to_string(),
            line: 10,
            title: "sample test".to_string(),
            title_path: vec!["suite".to_string(), "sample test".to_string()],
            project_name: "chromium".to_string(),
            engine: "chromium".to_string(),
            status: status.to_string(),
            retry: 0,
            duration_ms: 500,
            error_message: None,
            error_location: None,
            locator: None,
            expected: None,
            actual: None,
            near_matches: None,
            heal_suggestions: Vec::new(),
            failure_som_path: None,
            diff_paths: None,
            telemetry_events: Vec::new(),
            attachments: Vec::new(),
            repeat_each_index: 0,
            diagnosis: None,
            visited_routes: Vec::new(),
        }
    }

    #[test]
    fn clean_pass_skipped_and_interrupted_produce_no_diagnosis() {
        assert!(diagnose(&base_event("passed")).is_none());
        assert!(diagnose(&base_event("skipped")).is_none());
        assert!(diagnose(&base_event("interrupted")).is_none());
    }

    #[test]
    fn diagnoses_network_http_500_over_timeout() {
        let mut ev = base_event("failed");
        ev.error_message = Some("Timeout 5000ms exceeded waiting for locator".to_string());
        ev.telemetry_events = vec![
            serde_json::json!({
                "seq": 1,
                "timestamp_ms": 1000,
                "kind": {
                    "type": "http_failure",
                    "method": "POST",
                    "url": "https://app.example.com/api/orders",
                    "status": 500,
                    "body_preview": "Internal Server Error"
                }
            }),
            serde_json::json!({
                "seq": 2,
                "timestamp_ms": 1120,
                "kind": {
                    "type": "console_error",
                    "message": "Failed to load resource: the server responded with a status of 500"
                }
            }),
        ];

        let diag = diagnose(&ev).expect("expected diagnosis");
        assert_eq!(diag.category, FlakeCategory::Network);
        assert!(diag.confidence >= 0.90);
        assert!(diag.evidence.iter().any(|e| e.contains("HTTP 500 on POST /api/orders") && e.contains("120ms before failure")));
        assert!(diag.suggestion.contains("page.route()"));
    }

    #[test]
    fn diagnoses_network_request_failed() {
        let mut ev = base_event("failed");
        ev.error_message = Some("page.goto: net::ERR_CONNECTION_REFUSED".to_string());
        ev.telemetry_events = vec![serde_json::json!({
            "seq": 1,
            "timestamp_ms": 200,
            "kind": {
                "type": "request_failed",
                "method": "GET",
                "url": "http://127.0.0.1:4000/dashboard",
                "error_text": "net::ERR_CONNECTION_REFUSED"
            }
        })];

        let diag = diagnose(&ev).expect("expected diagnosis");
        assert_eq!(diag.category, FlakeCategory::Network);
        assert!(diag.confidence >= 0.85);
        assert!(diag.evidence.iter().any(|e| e.contains("ERR_CONNECTION_REFUSED")));
    }

    #[test]
    fn diagnoses_console_runtime_error() {
        let mut ev = base_event("failed");
        ev.error_message = Some("Timeout 5000ms exceeded".to_string());
        ev.telemetry_events = vec![serde_json::json!({
            "seq": 1,
            "timestamp_ms": 500,
            "kind": {
                "type": "uncaught_error",
                "message": "TypeError: Cannot read properties of undefined (reading 'total')"
            }
        })];

        let diag = diagnose(&ev).expect("expected diagnosis");
        assert_eq!(diag.category, FlakeCategory::ConsoleRuntimeError);
        assert!(diag.confidence >= 0.90);
        assert!(diag.evidence.iter().any(|e| e.contains("TypeError")));
    }

    #[test]
    fn diagnoses_late_navigation_and_detachment() {
        let mut ev = base_event("failed");
        ev.error_message = Some("Execution context was destroyed, most likely because of a navigation.".to_string());
        ev.telemetry_events = vec![serde_json::json!({
            "seq": 1,
            "timestamp_ms": 900,
            "kind": {
                "type": "frame_navigated",
                "frame_id": "main",
                "url": "https://app.example.com/login"
            }
        })];

        let diag = diagnose(&ev).expect("expected diagnosis");
        assert_eq!(diag.category, FlakeCategory::LateNavigation);
        assert!(diag.confidence >= 0.90);
        assert!(diag.evidence.iter().any(|e| e.contains("navigation")));
        assert!(diag.suggestion.contains("waitForURL"));
    }

    #[test]
    fn diagnoses_animation_or_stability_obscured_and_unstable() {
        let mut obscured = base_event("failed");
        obscured.locator = Some("button#checkout".to_string());
        obscured.error_message = Some(
            "Timeout 5000ms exceeded: <div class=\"modal\"> kept receiving the clicks aimed at button#checkout"
                .to_string(),
        );
        let d1 = diagnose(&obscured).expect("expected diagnosis");
        assert_eq!(d1.category, FlakeCategory::AnimationOrStability);
        assert!(d1.confidence >= 0.88);
        assert!(d1.evidence.iter().any(|e| e.contains("obscured")));

        let mut unstable = base_event("failed");
        unstable.error_message = Some("locator element is not stable".to_string());
        let d2 = diagnose(&unstable).expect("expected diagnosis");
        assert_eq!(d2.category, FlakeCategory::AnimationOrStability);
        assert!(d2.confidence >= 0.85);
    }

    #[test]
    fn diagnoses_locator_drift_with_near_matches_and_strict_mode() {
        let mut drifted = base_event("failed");
        drifted.locator = Some("role=button[name=\"Sign In\"]".to_string());
        drifted.error_message = Some("locator matched 0 elements: role=button[name=\"Sign In\"]".to_string());
        drifted.near_matches = Some(vec![NearMatchMeta {
            ref_id: 7,
            role: "button".to_string(),
            name: "Sign in".to_string(),
            test_id: None,
            placeholder: None,
        }]);
        let d1 = diagnose(&drifted).expect("expected diagnosis");
        assert_eq!(d1.category, FlakeCategory::LocatorDrift);
        assert!(d1.confidence >= 0.90);
        assert!(d1.evidence.iter().any(|e| e.contains("Near-match found") && e.contains("100% similarity")));

        let mut strict = base_event("failed");
        strict.locator = Some("button".to_string());
        strict.error_message = Some("locator matched 3 elements: button".to_string());
        let d2 = diagnose(&strict).expect("expected diagnosis");
        assert_eq!(d2.category, FlakeCategory::LocatorDrift);
        assert!(d2.summary.contains("strict mode"));
    }

    #[test]
    fn diagnoses_assertion_race_and_visual_diff() {
        let mut ev = base_event("failed");
        ev.retry = 1;
        ev.error_message = Some("\x1b[31mexpect(received).toBe(expected)\x1b[39m".to_string());
        ev.expected = Some("\"Loaded\"".to_string());
        ev.actual = Some("\"Loading...\"".to_string());
        let diag = diagnose(&ev).expect("expected diagnosis");
        assert_eq!(diag.category, FlakeCategory::AssertionRace);
        assert!(diag.confidence >= 0.80);
        assert!(diag.evidence.iter().any(|e| e.contains("Expected \"Loaded\" but received \"Loading...\"")));

        let mut visual = base_event("failed");
        visual.error_message = Some("Visual diff failed".to_string());
        visual.diff_paths = Some(DiffPathsMeta {
            expected: "exp.png".to_string(),
            actual: "act.png".to_string(),
            diff: Some("diff.png".to_string()),
        });
        let d_vis = diagnose(&visual).expect("expected visual diagnosis");
        assert_eq!(d_vis.category, FlakeCategory::AssertionRace);
        assert!(d_vis.evidence.iter().any(|e| e.contains("Visual screenshot diff")));
    }

    #[test]
    fn deterministic_mismatch_and_syntax_error_are_not_assertion_race() {
        let mut det = base_event("failed");
        det.retry = 0;
        det.error_message = Some("expect(received).toBe(expected)".to_string());
        det.expected = Some("\"string\"".to_string());
        det.actual = Some("\"undefined\"".to_string());
        let d1 = diagnose(&det).expect("fallback diagnosis");
        assert_eq!(d1.category, FlakeCategory::Unknown);

        let mut syn = base_event("failed");
        syn.retry = 1;
        syn.error_message = Some(
            "SyntaxError [ERR_UNSUPPORTED_TYPESCRIPT_SYNTAX]: TypeScript parameter property\ntest('x', () => expect(1).toBe(1));"
                .to_string(),
        );
        let d2 = diagnose(&syn).expect("fallback diagnosis");
        assert_eq!(d2.category, FlakeCategory::Unknown);
    }

    #[test]
    fn diagnoses_timeout_race() {
        let mut ev = base_event("failed");
        ev.duration_ms = 30_012;
        ev.error_message = Some("Test timeout of 30000ms exceeded.".to_string());
        let diag = diagnose(&ev).expect("expected diagnosis");
        assert_eq!(diag.category, FlakeCategory::TimeoutRace);
        assert!(diag.confidence >= 0.80);
        assert!(diag.evidence.iter().any(|e| e.contains("30012ms")));
    }

    #[test]
    fn diagnoses_unknown_fallback() {
        let mut ev = base_event("failed");
        ev.error_message = Some("Custom invariant violated: code 42".to_string());
        let diag = diagnose(&ev).expect("expected diagnosis");
        assert_eq!(diag.category, FlakeCategory::Unknown);
        assert!(diag.confidence <= 0.50);
    }

    #[test]
    fn diagnoses_flaky_retries() {
        let mut flaky_pass = base_event("passed");
        flaky_pass.retry = 1;
        flaky_pass.duration_ms = 420;
        let d1 = diagnose(&flaky_pass).expect("flaky pass should produce diagnosis");
        assert_eq!(d1.category, FlakeCategory::Unknown);
        assert!(d1.evidence.iter().any(|e| e.contains("Passed on retry 1")));

        let mut flaky_timeout = base_event("flaky");
        flaky_timeout.retry = 1;
        flaky_timeout.duration_ms = 5_100;
        flaky_timeout.error_message = Some("Timeout 5000ms exceeded.".to_string());
        let d2 = diagnose(&flaky_timeout).expect("flaky timeout should produce diagnosis");
        assert_eq!(d2.category, FlakeCategory::TimeoutRace);
        assert!(d2.evidence.iter().any(|e| e.contains("Passed on retry 1 after initial timeout")));
    }

    #[test]
    fn serializes_kebab_case_category_and_compact_line() {
        let diag = FlakeDiagnosis {
            category: FlakeCategory::ConsoleRuntimeError,
            confidence: 0.91,
            summary: "Page emitted a JavaScript runtime error.".to_string(),
            evidence: vec!["Uncaught page error: TypeError".to_string()],
            suggestion: "Fix the runtime exception.".to_string(),
        };
        let val = serde_json::to_value(&diag).unwrap();
        assert_eq!(val["category"], "console-runtime-error");
        assert_eq!(diag.compact_line(), "Diagnosis [console-runtime-error, 91%]: Page emitted a JavaScript runtime error.");
    }

    #[test]
    fn redacts_url_credentials_and_secret_query_params() {
        let mut ev = base_event("failed");
        ev.error_message = Some(
            "Timeout waiting after redirect to https://alice:supersecret@api.example.com/cb?token=tok_live_999"
                .to_string(),
        );
        ev.telemetry_events = vec![
            serde_json::json!({
                "seq": 1,
                "timestamp_ms": 1000,
                "kind": {
                    "type": "http_failure",
                    "method": "GET",
                    "url": "https://alice:supersecret@api.example.com/cb?token=tok_live_999&page=2",
                    "status": 500
                }
            }),
            serde_json::json!({
                "seq": 2,
                "timestamp_ms": 1050,
                "kind": {
                    "type": "request_failed",
                    "method": "POST",
                    "url": "https://bob:hunter2@auth.example.com",
                    "error_text": "net::ERR_CONNECTION_REFUSED"
                }
            }),
        ];

        let diag = diagnose(&ev).expect("expected diagnosis");
        assert_eq!(diag.category, FlakeCategory::Network);
        let serialized = serde_json::to_string(&diag).unwrap();
        assert!(!serialized.contains("supersecret"), "leaked password: {serialized}");
        assert!(!serialized.contains("hunter2"), "leaked password: {serialized}");
        assert!(!serialized.contains("tok_live_999"), "leaked token: {serialized}");
        assert!(serialized.contains("[REDACTED]"), "expected redaction marker: {serialized}");
        assert!(serialized.contains("page=2"), "harmless query param should be kept: {serialized}");
    }

    #[test]
    fn handles_multi_occurrence_ambiguous_count_and_bounded_inputs() {
        assert!(has_ambiguous_element_count(
            "locator matched 1 element in header, then locator matched 3 elements in modal"
        ));
        assert!(!has_ambiguous_element_count("locator matched 1 element"));

        // UTF-8 boundary truncation must never panic on multi-byte characters.
        let multibyte = "é".repeat(20_000); // 40,000 bytes (> 32 KiB)
        let truncated = truncate_utf8_bytes(&multibyte, MAX_ERROR_INSPECT_BYTES);
        assert!(truncated.len() <= MAX_ERROR_INSPECT_BYTES);
        assert!(truncated.is_char_boundary(truncated.len()));

        // Long strings in string_similarity stay bounded and return 1.0 on identical prefixes.
        let long_a = format!("{}tail-a", "x".repeat(500));
        let long_b = format!("{}tail-b", "x".repeat(500));
        assert!((string_similarity(&long_a, &long_b) - 1.0).abs() < f32::EPSILON);
    }
}
