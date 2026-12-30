//! Network interception, telemetry extraction, response body retrieval, and header normalization
//! for Playwright's Linux WebKit (`Network.*` protocol).

use std::collections::{BTreeMap, HashMap, VecDeque};

use base64::Engine as _;
use playright_engine::{EngineError, GlobSetMatcher};
use playright_protocol::{
    ErrorCode, InterceptedRequestPayload, NetworkDetail, NetworkDetailExtra,
    NetworkSecurityDetails, NetworkSizes, NetworkTiming, RouteResolution, TelemetryEventKind,
};
use serde_json::{json, Value};

use super::transport::WkConnection;

const MAX_TELEMETRY_HEADERS: usize = 100;
const MAX_HEADER_VALUE_BYTES: usize = 4096;
const MAX_POST_DATA_BYTES: usize = 65_536;
const MAX_TRACKED_RESPONSES: usize = 512;

/// Separator used by Playwright patched Linux WebKit to pack multiple `Set-Cookie` headers
/// into a single JSON object field (`wkInterceptableRequest.js`).
const PLAYWRIGHT_SET_COOKIE_SEPARATOR: &str = "playwright-set-cookie-separator";

/// Tracked in-flight request metadata for settle probe, redirects, and telemetry correlation.
#[derive(Debug, Clone)]
pub(crate) struct TrackedRequest {
    pub(crate) request_id: String,
    pub(crate) target_id: String,
    pub(crate) loader_id: Option<String>,
    pub(crate) url: String,
    pub(crate) method: String,
    pub(crate) resource_type: String,
    pub(crate) frame_id: Option<String>,
    pub(crate) frame_url: Option<String>,
    pub(crate) frame_origin: Option<String>,
    pub(crate) request_headers: BTreeMap<String, String>,
    pub(crate) post_data: Option<String>,
    pub(crate) timestamp_s: f64,
    pub(crate) wall_time_ms: f64,
    pub(crate) redirected_from: Option<String>,
}

/// An intercepted request awaiting `resolve_route_intercept`.
#[derive(Debug, Clone)]
pub(crate) struct PendingIntercept {
    pub(crate) target_id: String,
    pub(crate) request_id: String,
}

#[derive(Default)]
pub(crate) struct WkNetworkState {
    /// Active route patterns compiled into a glob set.
    pub(crate) route_patterns: Vec<String>,
    pub(crate) route_matcher: GlobSetMatcher,
    /// Stashed `requestWillBeSent` events waiting for `requestIntercepted` when interception is on.
    pub(crate) stashed_requests: HashMap<String, (String, Value)>,
    /// Currently in-flight requests keyed by `requestId`.
    pub(crate) in_flight: HashMap<String, TrackedRequest>,
    /// Maps `requestId` -> `targetId` for `Network.getResponseBody` lookups (bounded ring).
    pub(crate) response_targets: HashMap<String, String>,
    pub(crate) response_order: VecDeque<String>,
    /// Pending intercepted requests awaiting SDK resolution (`intercept_id -> PendingIntercept`).
    pub(crate) pending_intercepts: HashMap<String, PendingIntercept>,
    pub(crate) intercept_queue: VecDeque<InterceptedRequestPayload>,
    /// Tracks active WebSocket URLs by `requestId` for basic telemetry correlation.
    pub(crate) websockets: HashMap<String, String>,
}

impl WkNetworkState {
    pub(crate) fn interception_enabled(&self) -> bool {
        !self.route_patterns.is_empty()
    }

    pub(crate) fn record_response_target(&mut self, request_id: &str, target_id: &str) {
        if !self.response_targets.contains_key(request_id) {
            while self.response_targets.len() >= MAX_TRACKED_RESPONSES {
                if let Some(old) = self.response_order.pop_front() {
                    self.response_targets.remove(&old);
                } else {
                    break;
                }
            }
            self.response_order.push_back(request_id.to_string());
        }
        self.response_targets
            .insert(request_id.to_string(), target_id.to_string());
    }
}

/// Maps Playwright/Chromium abort error names to WebKit's `Network.interceptRequestWithError`
/// `errorType` enum (`wkInterceptableRequest.js`).
pub(crate) fn map_wk_abort_error_type(reason: Option<&str>) -> &'static str {
    let norm = reason.unwrap_or("failed").trim().to_ascii_lowercase();
    match norm.as_str() {
        "aborted" | "blockedbyclient" | "cancellation" => "Cancellation",
        "accessdenied" | "accesscontrol" => "AccessControl",
        "timedout" | "timeout" => "Timeout",
        _ => "General",
    }
}

/// Standard HTTP reason phrases matching `wkInterceptableRequest.js` (`network.statusText`).
pub(crate) fn http_status_text(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        418 => "I'm a teapot",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "OK",
    }
}

fn truncate_str(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Parses WebKit `headers` JSON object into a lowercase-keyed bounded `BTreeMap`,
/// normalizing Linux WebKit's `"playwright-set-cookie-separator"` into newline-joined
/// `set-cookie` entries (matching PlayRight's CDP/SDK convention).
pub(crate) fn parse_wk_headers(val: &Value, is_response: bool) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(obj) = val.as_object() else {
        return out;
    };
    for (k, v) in obj.iter().take(MAX_TELEMETRY_HEADERS) {
        let key = k.to_ascii_lowercase();
        let raw = match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let normalized = if is_response && key == "set-cookie" {
            raw.split(PLAYWRIGHT_SET_COOKIE_SEPARATOR)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            raw
        };
        out.insert(key, truncate_str(&normalized, MAX_HEADER_VALUE_BYTES));
    }
    out
}

/// Decodes WebKit's base64-encoded `request.postData` into a bounded UTF-8 string.
pub(crate) fn decode_wk_post_data(val: &Value) -> Option<String> {
    let raw = val.as_str().filter(|s| !s.is_empty())?;
    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(raw) {
        let bounded = &bytes[..bytes.len().min(MAX_POST_DATA_BYTES)];
        Some(String::from_utf8_lossy(bounded).into_owned())
    } else {
        Some(truncate_str(raw, MAX_POST_DATA_BYTES))
    }
}

fn wk_millis_to_roundish(v: f64) -> f64 {
    if !v.is_finite() || v <= 0.0 || (v + 1000.0).abs() < f64::EPSILON {
        -1.0
    } else {
        ((v * 1000.0) as i64) as f64 / 1000.0
    }
}

pub(crate) fn parse_wk_timing(wall_time_ms: f64, timing: &Value) -> Option<NetworkTiming> {
    if !timing.is_object() {
        return None;
    }
    let get = |k: &str| timing[k].as_f64().map(wk_millis_to_roundish).unwrap_or(-1.0);
    Some(NetworkTiming {
        start_time: wall_time_ms,
        domain_lookup_start: get("domainLookupStart"),
        domain_lookup_end: get("domainLookupEnd"),
        connect_start: get("connectStart"),
        secure_connection_start: get("secureConnectionStart"),
        connect_end: get("connectEnd"),
        request_start: get("requestStart"),
        response_start: get("responseStart"),
        response_end: -1.0,
    })
}

pub(crate) fn parse_wk_remote_addr(raw: &str) -> (Option<String>, Option<u16>) {
    if raw.is_empty() {
        return (None, None);
    }
    let colon = raw.rfind(':');
    let dot = raw.rfind('.');
    match (colon, dot) {
        (Some(c), None) => (
            Some(format!("[{}]", &raw[..c])),
            raw[c + 1..].parse::<u16>().ok(),
        ),
        (Some(c), Some(d)) if c > d => (
            Some(raw[..c].to_string()),
            raw[c + 1..].parse::<u16>().ok(),
        ),
        (_, Some(d)) => (
            Some(format!("[{}]", &raw[..d])),
            raw[d + 1..].parse::<u16>().ok(),
        ),
        _ => (None, None),
    }
}

pub(crate) fn build_request_started_event(req: &TrackedRequest) -> TelemetryEventKind {
    TelemetryEventKind::RequestStarted {
        method: req.method.clone(),
        url: req.url.clone(),
        request_id: Some(req.request_id.clone()),
        resource_type: Some(req.resource_type.clone()),
        detail: NetworkDetail {
            request_headers: req.request_headers.clone(),
            response_headers: BTreeMap::new(),
            status_text: None,
            post_data: req.post_data.clone(),
            frame_origin: req.frame_origin.clone(),
            extra: Some(Box::new(NetworkDetailExtra {
                frame_id: req.frame_id.clone(),
                frame_url: req.frame_url.clone(),
                redirected_from_request_id: req.redirected_from.clone(),
                request_headers_complete: Some(true),
                ..Default::default()
            })),
        },
    }
}

pub(crate) fn build_response_telemetry_event(
    req: &TrackedRequest,
    response_payload: &Value,
    metrics: Option<&Value>,
    finished_ts: Option<f64>,
) -> TelemetryEventKind {
    let status = response_payload["status"].as_u64().unwrap_or(0) as u16;
    let status_text = response_payload["statusText"]
        .as_str()
        .map(ToString::to_string)
        .filter(|s| !s.is_empty());
    let response_headers = parse_wk_headers(&response_payload["headers"], true);
    let mut request_headers = req.request_headers.clone();
    let wire_req_headers = parse_wk_headers(&response_payload["requestHeaders"], false);
    if !wire_req_headers.is_empty() {
        for (k, v) in wire_req_headers {
            request_headers.insert(k, v);
        }
    }

    let mut timing = parse_wk_timing(req.wall_time_ms, &response_payload["timing"]);
    if let (Some(ref mut t), Some(ts)) = (&mut timing, finished_ts) {
        let delta_ms = (ts - req.timestamp_s) * 1000.0;
        if delta_ms.is_finite() && delta_ms >= 0.0 {
            t.response_end = ((delta_ms * 1000.0) as i64) as f64 / 1000.0;
        }
    }

    let (remote_ip, remote_port) = metrics
        .and_then(|m| m["remoteAddress"].as_str())
        .map(parse_wk_remote_addr)
        .unwrap_or((None, None));
    let http_version = metrics
        .and_then(|m| m["protocol"].as_str())
        .map(ToString::to_string);
    let sizes = metrics.map(|m| NetworkSizes {
        request_body_size: req.post_data.as_ref().map(|s| s.len() as u64).unwrap_or(0),
        request_headers_size: m["requestHeaderBytesSent"].as_u64().unwrap_or(0),
        response_body_size: m["responseBodyBytesReceived"].as_u64().unwrap_or(0),
        response_headers_size: m["responseHeaderBytesReceived"].as_u64().unwrap_or(0),
    });

    let cert = &response_payload["security"]["certificate"];
    let sec_proto = metrics
        .and_then(|m| m["securityConnection"]["protocol"].as_str())
        .map(ToString::to_string);
    let security_details = if sec_proto.is_some() || cert.is_object() {
        Some(NetworkSecurityDetails {
            issuer: None,
            protocol: sec_proto,
            subject_name: cert["subject"].as_str().map(ToString::to_string),
            valid_from: cert["validFrom"].as_f64(),
            valid_to: cert["validUntil"].as_f64(),
        })
    } else {
        None
    };

    let detail = NetworkDetail {
        request_headers,
        response_headers,
        status_text,
        post_data: req.post_data.clone(),
        frame_origin: req.frame_origin.clone(),
        extra: Some(Box::new(NetworkDetailExtra {
            frame_id: req.frame_id.clone(),
            frame_url: req.frame_url.clone(),
            redirected_from_request_id: req.redirected_from.clone(),
            timing,
            sizes,
            from_service_worker: Some(
                response_payload["source"].as_str() == Some("service-worker"),
            ),
            http_version,
            remote_ip,
            remote_port,
            security_details,
            request_headers_complete: Some(true),
        })),
    };

    if status >= 400 {
        TelemetryEventKind::HttpFailure {
            method: req.method.clone(),
            url: req.url.clone(),
            status,
            body_preview: None,
            request_id: Some(req.request_id.clone()),
            detail,
        }
    } else {
        TelemetryEventKind::HttpRequest {
            method: req.method.clone(),
            url: req.url.clone(),
            status,
            request_id: Some(req.request_id.clone()),
            detail,
        }
    }
}

pub(crate) fn build_request_failed_event(
    req: &TrackedRequest,
    error_text: &str,
) -> TelemetryEventKind {
    TelemetryEventKind::RequestFailed {
        method: req.method.clone(),
        url: req.url.clone(),
        error_text: error_text.to_string(),
        request_id: Some(req.request_id.clone()),
        detail: NetworkDetail {
            request_headers: req.request_headers.clone(),
            response_headers: BTreeMap::new(),
            status_text: None,
            post_data: req.post_data.clone(),
            frame_origin: req.frame_origin.clone(),
            extra: Some(Box::new(NetworkDetailExtra {
                frame_id: req.frame_id.clone(),
                frame_url: req.frame_url.clone(),
                redirected_from_request_id: req.redirected_from.clone(),
                request_headers_complete: Some(true),
                ..Default::default()
            })),
        },
    }
}

/// Applies Playwright's `Network.setInterceptionEnabled` + `setResourceCachingDisabled` +
/// `addInterception` to a target session (`wkPage.js`).
pub(crate) async fn apply_interception_state(
    conn: &WkConnection,
    page_proxy_id: &str,
    target_id: &str,
    enabled: bool,
) {
    let _ = conn
        .call_target(
            page_proxy_id,
            target_id,
            "Network.setInterceptionEnabled",
            Some(json!({ "enabled": enabled })),
        )
        .await;
    let _ = conn
        .call_target(
            page_proxy_id,
            target_id,
            "Network.setResourceCachingDisabled",
            Some(json!({ "disabled": enabled })),
        )
        .await;
    if enabled {
        let _ = conn
            .call_target(
                page_proxy_id,
                target_id,
                "Network.addInterception",
                Some(json!({
                    "url": ".*",
                    "stage": "request",
                    "isRegex": true,
                })),
            )
            .await;
    }
}

/// Resolves an intercepted WebKit network request via `Network.interceptWithRequest`,
/// `Network.interceptRequestWithResponse`, or `Network.interceptRequestWithError`.
pub(crate) async fn resolve_wk_intercept(
    conn: &WkConnection,
    page_proxy_id: &str,
    target_id: &str,
    request_id: &str,
    resolution: RouteResolution,
) -> Result<(), EngineError> {
    match resolution {
        RouteResolution::Abort { error_reason } => {
            let error_type = map_wk_abort_error_type(error_reason.as_deref());
            let _ = conn
                .call_target(
                    page_proxy_id,
                    target_id,
                    "Network.interceptRequestWithError",
                    Some(json!({
                        "requestId": request_id,
                        "errorType": error_type,
                    })),
                )
                .await;
            Ok(())
        }
        RouteResolution::Fulfill {
            status,
            headers,
            body_base64,
        } => {
            if (300..400).contains(&status) {
                return Err(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    format!("Cannot fulfill with redirect status: {status}"),
                    false,
                ));
            }
            let mut lc_headers = serde_json::Map::new();
            let mut mime_type: Option<String> = None;
            for (k, v) in headers {
                let lower = k.to_ascii_lowercase();
                if lower == "content-type" {
                    mime_type = v.split(';').next().map(|s| s.trim().to_string());
                }
                lc_headers.insert(lower, Value::String(v));
            }
            let content = body_base64.unwrap_or_default();
            let has_b64 = !content.is_empty();
            let mime = mime_type.unwrap_or_else(|| {
                if has_b64 {
                    "application/octet-stream".to_string()
                } else {
                    "text/plain".to_string()
                }
            });
            let _ = conn
                .call_target(
                    page_proxy_id,
                    target_id,
                    "Network.interceptRequestWithResponse",
                    Some(json!({
                        "requestId": request_id,
                        "status": status,
                        "statusText": http_status_text(status),
                        "mimeType": mime,
                        "headers": Value::Object(lc_headers),
                        "base64Encoded": true,
                        "content": content,
                    })),
                )
                .await;
            Ok(())
        }
        RouteResolution::Continue {
            url,
            method,
            headers,
            post_data_base64,
        } => {
            let mut params = json!({ "requestId": request_id });
            if let Some(u) = url {
                params["url"] = json!(u);
            }
            if let Some(m) = method {
                params["method"] = json!(m);
            }
            if let Some(hdrs) = headers {
                params["headers"] = json!(hdrs);
            }
            if let Some(pd) = post_data_base64 {
                params["postData"] = json!(pd);
            }
            let _ = conn
                .call_target(
                    page_proxy_id,
                    target_id,
                    "Network.interceptWithRequest",
                    Some(params),
                )
                .await;
            Ok(())
        }
    }
}
