use base64::Engine as _;

use super::*;

pub(super) fn merge_cdp_frame_tree(guard: &mut PageTelemetryState, node: &Value, cdp_session_id: &str) {
    if let Some(frame_obj) = node.get("frame") {
        if let Some(frame_id) = frame_obj["id"].as_str() {
            let parent_id = frame_obj["parentId"].as_str().map(ToString::to_string);
            let name = frame_obj["name"].as_str().unwrap_or("").to_string();
            let base_url = frame_obj["url"].as_str().unwrap_or("");
            let fragment = frame_obj["urlFragment"].as_str().unwrap_or("");
            let full_url = if fragment.is_empty() {
                base_url.to_string()
            } else {
                format!("{base_url}{fragment}")
            };
            guard.frames.insert(frame_id.to_string());
            let owned_by_oopif = guard
                .oopif_sessions
                .iter()
                .find(|(_, root_fid)| root_fid.as_str() == frame_id)
                .map(|(sid, _)| sid.clone());
            let effective_sid = owned_by_oopif.unwrap_or_else(|| cdp_session_id.to_string());
            let loader_id = frame_obj["loaderId"].as_str().map(ToString::to_string);
            let need_ctx = guard
                .frame_tree
                .get(frame_id)
                .is_none_or(|e| e.cdp_session_id != effective_sid || e.execution_context_id.is_none());
            let pending_ctx = if need_ctx {
                guard.take_pending_default_context(frame_id, &effective_sid)
            } else {
                None
            };
            if let Some(existing) = guard.frame_tree.get_mut(frame_id) {
                if parent_id.is_some() {
                    existing.parent_frame_id = parent_id;
                }
                if !name.is_empty() || existing.name.is_empty() {
                    existing.name = name;
                }
                if !full_url.is_empty() {
                    existing.url = full_url;
                }
                if loader_id.is_some() {
                    existing.loader_id = loader_id;
                }
                if existing.cdp_session_id != effective_sid {
                    existing.cdp_session_id = effective_sid;
                    existing.execution_context_id = pending_ctx;
                } else if existing.execution_context_id.is_none() {
                    existing.execution_context_id = pending_ctx;
                }
            } else {
                let order = guard.next_frame_order();
                guard.frame_tree.insert(
                    frame_id.to_string(),
                    TrackedFrame {
                        frame_id: frame_id.to_string(),
                        parent_frame_id: parent_id,
                        name,
                        url: full_url,
                        cdp_session_id: effective_sid,
                        execution_context_id: pending_ctx,
                        loader_id,
                        attached_emitted: true,
                        order,
                    },
                );
            }
        }
    }
    if let Some(children) = node["childFrames"].as_array() {
        for child in children {
            merge_cdp_frame_tree(guard, child, cdp_session_id);
        }
    }
}

/// `Network.getRequestPostData`, bounded: the body of a request too large to be inlined.
pub(super) async fn fetch_request_post_data(conn: &CdpConnection, sid: &str, req_id: &str) -> Option<String> {
    match tokio::time::timeout(
        Duration::from_millis(300),
        conn.call(Some(sid), "Network.getRequestPostData", Some(json!({ "requestId": req_id }))),
    )
    .await
    {
        Ok(Ok(v)) => v["postData"].as_str().map(cap_post_data),
        _ => None,
    }
}

pub(super) type DownloadOwners = HashMap<String, (Arc<Mutex<PageTelemetryState>>, String, String)>;

/// A `Browser.downloadWillBegin` (`begin`) or `Browser.downloadProgress` for its owner page.
/// `false`: nobody owns it yet (a progress is non-final or for a known download otherwise).
pub(super) async fn route_download_event(
    dispatchers: &TelemetryMap,
    downloads: &mut DownloadOwners,
    begin: bool,
    params: &Value,
) -> bool {
    if begin {
        return route_download_begin(dispatchers, downloads, params).await;
    }
    let guid = params["guid"].as_str().unwrap_or_default();
    let state = params["state"].as_str().unwrap_or_default();
    if state == "inProgress" || guid.is_empty() {
        return true;
    }
    let Some((st, url, name)) = downloads.remove(guid) else {
        return false;
    };
    let guard = st.lock().await;
    let (state, path, error) = if state == "completed" {
        let ctx_id = if guard.is_default_context {
            ""
        } else {
            guard.browser_context_id.as_str()
        };
        let p = download_dir(ctx_id).join(guid);
        ("completed", Some(p.to_string_lossy().to_string()), None)
    } else {
        ("canceled", None, Some("canceled".to_string()))
    };
    let _ = guard.events_tx.send(EngineRawEvent::Telemetry(TelemetryEventKind::Download {
        download_id: guid.to_string(),
        url,
        suggested_filename: name,
        state: state.to_string(),
        path,
        error,
    }));
    true
}

/// Retries the queued download events in arrival order (a begin before its progress); an event
/// still unowned after 10 s is dropped.
pub(super) async fn retry_unrouted_downloads(
    dispatchers: &TelemetryMap,
    downloads: &mut DownloadOwners,
    queue: &mut VecDeque<(std::time::Instant, bool, Value)>,
) {
    let waiting = std::mem::take(queue);
    for (at, begin, params) in waiting {
        if at.elapsed() > Duration::from_secs(10) {
            continue;
        }
        if !route_download_event(dispatchers, downloads, begin, &params).await {
            queue.push_back((at, begin, params));
        }
    }
}

/// Hands a `Browser.downloadWillBegin` to the page owning its frame (true), or reports that no
/// page does (yet).
pub(super) async fn route_download_begin(
    dispatchers: &TelemetryMap,
    downloads: &mut DownloadOwners,
    params: &Value,
) -> bool {
    let frame_id = params["frameId"].as_str().unwrap_or_default();
    let guid = params["guid"].as_str().unwrap_or_default().to_string();
    if guid.is_empty() {
        return true;
    }
    let url = params["url"].as_str().unwrap_or_default().to_string();
    let name = params["suggestedFilename"].as_str().unwrap_or("download").to_string();
    let mut owner = None;
    for st in dispatchers.read().await.values() {
        if st.lock().await.frames.contains(frame_id) {
            owner = Some(st.clone());
            break;
        }
    }
    let Some(st) = owner else {
        return false;
    };
    let _ = st.lock().await.events_tx.send(EngineRawEvent::Telemetry(TelemetryEventKind::Download {
        download_id: guid.clone(),
        url: url.clone(),
        suggested_filename: name.clone(),
        state: "started".to_string(),
        path: None,
        error: None,
    }));
    downloads.insert(guid, (st, url, name));
    true
}

pub(super) fn extract_cdp_console_location(params: &Value) -> Option<ConsoleLocation> {
    let frame = params["stackTrace"]["callFrames"]
        .as_array()
        .and_then(|frames| frames.first())?;
    Some(ConsoleLocation {
        url: frame["url"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(4096)
            .collect(),
        line_number: frame["lineNumber"].as_u64().unwrap_or(0) as u32,
        column_number: frame["columnNumber"].as_u64().unwrap_or(0) as u32,
    })
}

const MAX_CONSOLE_TEXT_CHARS: usize = 16_384;
const MAX_FRAME_URL_CHARS: usize = 4_096;
const MAX_PREVIEW_DEPTH: usize = 4;
const MAX_PREVIEW_BYTES: usize = 16_384;

fn cap_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn format_cdp_preview_prop_value(prop: &Value, depth: usize) -> String {
    let ptype = prop["type"].as_str().unwrap_or("");
    let subtype = prop["subtype"].as_str().unwrap_or("");
    if subtype == "null" {
        return "null".to_string();
    }
    if depth < MAX_PREVIEW_DEPTH {
        if let Some(sub) = prop.get("valuePreview").filter(|v| v.is_object()) {
            return format_cdp_object_preview(sub, depth + 1);
        }
    }
    let val = prop["value"].as_str().unwrap_or("");
    match ptype {
        "string" => format!("'{}'", cap_chars(val, 512)),
        "undefined" => "undefined".to_string(),
        "object" if val.is_empty() => {
            if subtype == "array" {
                "Array".to_string()
            } else {
                "Object".to_string()
            }
        }
        _ if !val.is_empty() => cap_chars(val, 512),
        _ => ptype.to_string(),
    }
}

fn format_cdp_object_preview(preview: &Value, depth: usize) -> String {
    let subtype = preview["subtype"].as_str().unwrap_or("");
    let desc = preview["description"].as_str().unwrap_or("Object");
    let overflow = preview["overflow"].as_bool().unwrap_or(false);
    if matches!(subtype, "regexp" | "date" | "error") {
        return cap_chars(desc, 1024);
    }
    if subtype == "null" {
        return "null".to_string();
    }
    if depth >= MAX_PREVIEW_DEPTH {
        return if subtype == "array" {
            "[Array]".to_string()
        } else {
            format!("[{}]", cap_chars(desc, 64))
        };
    }
    let formatted = if subtype == "array" {
        let mut items: Vec<String> = preview["properties"]
            .as_array()
            .into_iter()
            .flatten()
            .take(100)
            .map(|p| format_cdp_preview_prop_value(p, depth + 1))
            .collect();
        if overflow {
            items.push("…".to_string());
        }
        format!("[{}]", items.join(", "))
    } else if let Some(entries) = preview["entries"].as_array() {
        let mut parts: Vec<String> = entries
            .iter()
            .take(100)
            .map(|e| {
                let v = format_cdp_object_preview(&e["value"], depth + 1);
                if let Some(k) = e.get("key").filter(|k| k.is_object()) {
                    format!("{} => {v}", format_cdp_object_preview(k, depth + 1))
                } else {
                    v
                }
            })
            .collect();
        if overflow {
            parts.push("…".to_string());
        }
        format!("{desc} {{{}}}", parts.join(", "))
    } else if let Some(props) = preview["properties"].as_array() {
        let mut parts: Vec<String> = props
            .iter()
            .take(100)
            .map(|p| {
                let name = cap_chars(p["name"].as_str().unwrap_or(""), 128);
                let val = format_cdp_preview_prop_value(p, depth + 1);
                format!("{name}: {val}")
            })
            .collect();
        if overflow {
            parts.push("…".to_string());
        }
        if desc == "Object" || desc.is_empty() {
            format!("{{{}}}", parts.join(", "))
        } else {
            format!("{desc} {{{}}}", parts.join(", "))
        }
    } else {
        desc.to_string()
    };
    if formatted.len() > MAX_PREVIEW_BYTES {
        let mut end = MAX_PREVIEW_BYTES;
        while !formatted.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &formatted[..end])
    } else {
        formatted
    }
}

pub(super) fn format_cdp_console_arg(a: &Value) -> String {
    if a["type"].as_str() == Some("string") {
        if let Some(s) = a["value"].as_str() {
            return cap_chars(s, MAX_CONSOLE_TEXT_CHARS);
        }
    }
    if let Some(preview) = a.get("preview").filter(|p| p.is_object()) {
        return format_cdp_object_preview(preview, 0);
    }
    if let Some(s) = a["value"].as_str() {
        return cap_chars(s, MAX_CONSOLE_TEXT_CHARS);
    }
    if let Some(d) = a["description"].as_str() {
        return cap_chars(d, MAX_CONSOLE_TEXT_CHARS);
    }
    if let Some(u) = a["unserializableValue"].as_str() {
        return cap_chars(u, MAX_CONSOLE_TEXT_CHARS);
    }
    if a.get("value").is_some_and(|v| !v.is_null()) {
        return cap_chars(&a["value"].to_string(), MAX_CONSOLE_TEXT_CHARS);
    }
    if a["subtype"].as_str() == Some("null") {
        return "null".to_string();
    }
    a["type"].as_str().unwrap_or("undefined").to_string()
}

fn normalize_http_version(proto: &str) -> String {
    let lower = proto.trim().to_ascii_lowercase();
    match lower.as_str() {
        "h2" | "http/2" | "http/2.0" => "HTTP/2.0".to_string(),
        "h3" | "http/3" | "http/3.0" => "HTTP/3.0".to_string(),
        "http/1.1" => "HTTP/1.1".to_string(),
        "http/1.0" => "HTTP/1.0".to_string(),
        "" => "HTTP/1.1".to_string(),
        _ => proto.trim().to_ascii_uppercase(),
    }
}

fn parse_cdp_timing(resp: &Value, wall_time_secs: Option<f64>) -> Option<playright_protocol::NetworkTiming> {
    let t = resp.get("timing")?.as_object()?;
    let f = |k: &str| t.get(k).and_then(Value::as_f64).unwrap_or(-1.0);
    let start_time = wall_time_secs
        .filter(|w| w.is_finite() && *w > 0.0)
        .map(|w| w * 1000.0)
        .unwrap_or(-1.0);
    Some(playright_protocol::NetworkTiming {
        start_time,
        domain_lookup_start: f("dnsStart"),
        domain_lookup_end: f("dnsEnd"),
        connect_start: f("connectStart"),
        secure_connection_start: f("sslStart"),
        connect_end: f("connectEnd"),
        request_start: f("sendStart"),
        response_start: f("receiveHeadersEnd"),
        response_end: -1.0,
    })
}

fn estimate_headers_bytes(headers: &BTreeMap<String, String>) -> u64 {
    headers
        .iter()
        .map(|(k, v)| (k.len() + v.len() + 4) as u64)
        .sum()
}

fn parse_cdp_sizes(
    req_headers: &BTreeMap<String, String>,
    resp_headers: &BTreeMap<String, String>,
    post_data: Option<&str>,
    resp: &Value,
) -> playright_protocol::NetworkSizes {
    let resp_headers_size = resp["headersText"]
        .as_str()
        .map(|s| s.len() as u64)
        .unwrap_or_else(|| estimate_headers_bytes(resp_headers));
    let req_headers_size = resp["requestHeadersText"]
        .as_str()
        .map(|s| s.len() as u64)
        .unwrap_or_else(|| estimate_headers_bytes(req_headers));
    let encoded_data_length = resp["encodedDataLength"].as_u64().unwrap_or(0);
    let resp_body_size = resp_headers
        .get("content-length")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(encoded_data_length);
    playright_protocol::NetworkSizes {
        request_body_size: post_data.map(|s| s.len() as u64).unwrap_or(0),
        request_headers_size: req_headers_size,
        response_body_size: resp_body_size,
        response_headers_size: resp_headers_size,
    }
}

fn parse_cdp_security_details(resp: &Value) -> Option<playright_protocol::NetworkSecurityDetails> {
    let s = resp.get("securityDetails")?.as_object()?;
    Some(playright_protocol::NetworkSecurityDetails {
        issuer: s.get("issuer").and_then(Value::as_str).map(ToString::to_string),
        protocol: s.get("protocol").and_then(Value::as_str).map(ToString::to_string),
        subject_name: s
            .get("subjectName")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        valid_from: s.get("validFrom").and_then(Value::as_f64),
        valid_to: s.get("validTo").and_then(Value::as_f64),
    })
}

fn build_cdp_response_detail(
    request_headers: BTreeMap<String, String>,
    post_data: Option<String>,
    frame_id: Option<String>,
    frame_url: Option<String>,
    redirected_from_request_id: Option<String>,
    wall_time_secs: Option<f64>,
    resp: &Value,
) -> NetworkDetail {
    let response_headers = cap_headers(&resp["headers"]);
    let status_text = resp["statusText"].as_str().map(ToString::to_string);
    let sizes = parse_cdp_sizes(&request_headers, &response_headers, post_data.as_deref(), resp);
    let timing = parse_cdp_timing(resp, wall_time_secs);
    let from_service_worker = resp["fromServiceWorker"].as_bool();
    let http_version = resp["protocol"].as_str().map(normalize_http_version);
    let remote_ip = resp["remoteIPAddress"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let remote_port = resp["remotePort"]
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p > 0);
    let security_details = parse_cdp_security_details(resp);
    NetworkDetail {
        request_headers,
        response_headers,
        status_text,
        post_data,
        frame_origin: None,
        extra: Some(Box::new(playright_protocol::NetworkDetailExtra {
            frame_id,
            frame_url,
            redirected_from_request_id,
            timing,
            sizes: Some(sizes),
            from_service_worker,
            http_version,
            remote_ip,
            remote_port,
            security_details,
            request_headers_complete: None,
        })),
    }
}

/// Emits a finalized `HttpRequest` or `HttpFailure` telemetry event, fetching large non-inlined
/// POST bodies or 4xx/5xx error bodies asynchronously off the router loop when needed.
async fn emit_http_request_event(
    conn: &Arc<CdpConnection>,
    sid: &str,
    state_arc: &Arc<Mutex<PageTelemetryState>>,
    req_id: String,
    mut pending: PendingExtraInfoResponse,
) {
    pending
        .detail
        .extra
        .get_or_insert_with(Default::default)
        .request_headers_complete = Some(pending.got_request_extra);
    let effective_sid = if pending.cdp_session_id.is_empty() {
        sid
    } else {
        pending.cdp_session_id.as_str()
    };
    if pending.is_error {
        let (conn_clone, sid_clone, state_clone) = (
            Arc::clone(conn),
            effective_sid.to_string(),
            Arc::clone(state_arc),
        );
        tokio::spawn(async move {
            let mut detail = pending.detail;
            if detail.post_data.is_none() && pending.needs_post_data {
                detail.post_data = fetch_request_post_data(&conn_clone, &sid_clone, &req_id).await;
            }
            let body_preview = match tokio::time::timeout(
                Duration::from_millis(500),
                conn_clone.call(
                    Some(&sid_clone),
                    "Network.getResponseBody",
                    Some(json!({ "requestId": req_id })),
                ),
            )
            .await
            {
                Ok(Ok(v)) => {
                    if v["base64Encoded"].as_bool().unwrap_or(false) {
                        v["body"].as_str().and_then(|s| {
                            base64::engine::general_purpose::STANDARD
                                .decode(s)
                                .ok()
                                .map(|raw| {
                                    String::from_utf8_lossy(&raw)
                                        .chars()
                                        .take(512)
                                        .collect::<String>()
                                })
                        })
                    } else {
                        v["body"]
                            .as_str()
                            .map(|s| s.chars().take(512).collect::<String>())
                    }
                }
                _ => None,
            };
            let mut guard = state_clone.lock().await;
            let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                TelemetryEventKind::HttpFailure {
                    method: pending.method,
                    url: pending.url,
                    status: pending.status,
                    body_preview,
                    request_id: (!pending.hop_id.is_empty()).then_some(pending.hop_id),
                    detail,
                },
            ));
            guard.in_flight.remove(&req_id);
        });
    } else if pending.needs_post_data {
        let (conn_clone, sid_clone, state_clone) = (
            Arc::clone(conn),
            effective_sid.to_string(),
            Arc::clone(state_arc),
        );
        tokio::spawn(async move {
            let mut detail = pending.detail;
            detail.post_data = fetch_request_post_data(&conn_clone, &sid_clone, &req_id).await;
            let guard = state_clone.lock().await;
            let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                TelemetryEventKind::HttpRequest {
                    method: pending.method,
                    url: pending.url,
                    status: pending.status,
                    request_id: (!pending.hop_id.is_empty()).then_some(pending.hop_id),
                    detail,
                },
            ));
        });
    } else {
        let guard = state_arc.lock().await;
        let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
            TelemetryEventKind::HttpRequest {
                method: pending.method,
                url: pending.url,
                status: pending.status,
                request_id: (!pending.hop_id.is_empty()).then_some(pending.hop_id),
                detail: pending.detail,
            },
        ));
    }
}

pub(super) async fn cdp_browser_event_router(
    mut rx: mpsc::UnboundedReceiver<CdpEvent>,
    dispatchers: TelemetryMap,
    download_retry_notify: Arc<Notify>,
    shutting_down: Arc<AtomicBool>,
) {
    // guid -> (page that started the download, url, suggested filename)
    let mut downloads: DownloadOwners = HashMap::new();
    // Download events (`true`: willBegin, `false`: a terminal progress) whose frame or download
    // no page owns yet, retried when a frame attaches and on a short tick.
    let mut unrouted_downloads: VecDeque<(std::time::Instant, bool, Value)> = VecDeque::new();
    loop {
        if unrouted_downloads.is_empty() {
            let Some(ev) = rx.recv().await else {
                break;
            };
            if shutting_down.load(Ordering::Relaxed) {
                break;
            }
            if matches!(
                ev.method.as_str(),
                "Browser.downloadWillBegin" | "Browser.downloadProgress"
            ) {
                let begin = ev.method == "Browser.downloadWillBegin";
                if !route_download_event(&dispatchers, &mut downloads, begin, &ev.params).await {
                    if unrouted_downloads.len() >= 32 {
                        unrouted_downloads.pop_front();
                    }
                    unrouted_downloads.push_back((
                        std::time::Instant::now(),
                        begin,
                        ev.params,
                    ));
                }
            }
        } else {
            let notified = download_retry_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            tokio::select! {
                maybe_ev = rx.recv() => {
                    let Some(ev) = maybe_ev else {
                        break;
                    };
                    if shutting_down.load(Ordering::Relaxed) {
                        break;
                    }
                    if matches!(
                        ev.method.as_str(),
                        "Browser.downloadWillBegin" | "Browser.downloadProgress"
                    ) {
                        let begin = ev.method == "Browser.downloadWillBegin";
                        if !route_download_event(&dispatchers, &mut downloads, begin, &ev.params).await {
                            if unrouted_downloads.len() >= 32 {
                                unrouted_downloads.pop_front();
                            }
                            unrouted_downloads.push_back((
                                std::time::Instant::now(),
                                begin,
                                ev.params,
                            ));
                        }
                    }
                }
                _ = notified => {
                    retry_unrouted_downloads(&dispatchers, &mut downloads, &mut unrouted_downloads).await;
                }
                _ = tokio::time::sleep(Duration::from_millis(250)) => {
                    retry_unrouted_downloads(&dispatchers, &mut downloads, &mut unrouted_downloads).await;
                }
            }
        }
    }
}

pub(super) struct OopifInitSnapshot {
    pub(super) js_enabled: bool,
    pub(super) exposed_names: Vec<String>,
    pub(super) active_fetch_params: Option<Value>,
    pub(super) intercept_file_chooser: bool,
    pub(super) has_touch: bool,
    pub(super) ignore_https_errors: bool,
    pub(super) user_agent: Option<String>,
    pub(super) worker_ua_override: Option<Value>,
    pub(super) worker_locale: Option<String>,
    pub(super) worker_timezone: Option<String>,
    pub(super) media_params: Option<Value>,
    pub(super) page_init_scripts: Vec<String>,
    pub(super) context_init_scripts: Option<Arc<Mutex<Vec<String>>>>,
    pub(super) context_extra_headers: Option<Arc<Mutex<BTreeMap<String, String>>>>,
    pub(super) page_extra_headers: BTreeMap<String, String>,
    pub(super) context_offline: Option<Arc<AtomicBool>>,
    pub(super) context_geolocation: Option<Arc<Mutex<Option<GeolocationSpec>>>>,
    pub(super) origin_seeds: Option<OriginSeedMap>,
    pub(super) http_credentials: Option<HttpCredentialsSpec>,
    pub(super) bypass_csp: bool,
    pub(super) block_service_workers: bool,
}

pub(super) async fn initialize_oopif_session(
    conn_f: Arc<CdpConnection>,
    fsid: String,
    waiting: bool,
    snap: OopifInitSnapshot,
) {
    let short = Duration::from_millis(1500);
    let (_, _, _, _, _, _, _, auto_attach_res) = tokio::join!(
        conn_f.call_with_timeout(Some(&fsid), "Page.enable", None, short),
        conn_f.call_with_timeout(Some(&fsid), "Runtime.enable", None, short),
        conn_f.call_with_timeout(Some(&fsid), "Network.enable", None, short),
        conn_f.call_with_timeout(Some(&fsid), "DOM.enable", None, short),
        conn_f.call_with_timeout(Some(&fsid), "Log.enable", None, short),
        crate::isolated_world::register_target_bootstraps(&conn_f, &fsid),
        conn_f.call_with_timeout(
            Some(&fsid),
            "Emulation.setFocusEmulationEnabled",
            Some(json!({ "enabled": true })),
            short,
        ),
        conn_f.call_with_timeout(
            Some(&fsid),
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
    if auto_attach_res.is_err() {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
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

    if let Some(ctx_scripts_arc) = snap.context_init_scripts {
        let scripts = ctx_scripts_arc.lock().await.clone();
        for sc in scripts {
            let _ = conn_f
                .call_with_timeout(
                    Some(&fsid),
                    "Page.addScriptToEvaluateOnNewDocument",
                    Some(json!({ "source": sc })),
                    short,
                )
                .await;
        }
    }
    for sc in snap.page_init_scripts {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Page.addScriptToEvaluateOnNewDocument",
                Some(json!({ "source": sc })),
                short,
            )
            .await;
    }
    if let Some(seeds_arc) = snap.origin_seeds {
        let pending_seeds: Vec<(String, String)> = seeds_arc
            .lock()
            .await
            .iter()
            .map(|(origin, entry)| (origin.clone(), entry.script.clone()))
            .collect();
        for (origin, sc) in pending_seeds {
            if let Ok(res) = conn_f
                .call_with_timeout(
                    Some(&fsid),
                    "Page.addScriptToEvaluateOnNewDocument",
                    Some(json!({ "source": sc })),
                    short,
                )
                .await
            {
                if let Some(id) = res["identifier"].as_str() {
                    if let Some(entry) = seeds_arc.lock().await.get_mut(&origin) {
                        entry.registered.push((fsid.clone(), id.to_string()));
                    } else {
                        let _ = conn_f
                            .call_with_timeout(
                                Some(&fsid),
                                "Page.removeScriptToEvaluateOnNewDocument",
                                Some(json!({ "identifier": id })),
                                short,
                            )
                            .await;
                    }
                }
            }
        }
    }

    let raw_headers = match snap.context_extra_headers {
        Some(arc) => arc.lock().await.clone(),
        None => BTreeMap::new(),
    };
    let effective_headers = merge_extra_headers(
        &raw_headers,
        &snap.page_extra_headers,
        snap.http_credentials.as_ref(),
    );
    if !effective_headers.is_empty() {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Network.setExtraHTTPHeaders",
                Some(json!({ "headers": effective_headers })),
                short,
            )
            .await;
    }
    if snap
        .context_offline
        .as_ref()
        .is_some_and(|o| o.load(Ordering::Relaxed))
    {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Network.emulateNetworkConditions",
                Some(json!({
                    "offline": true,
                    "latency": 0,
                    "downloadThroughput": -1,
                    "uploadThroughput": -1,
                })),
                short,
            )
            .await;
    }
    if let Some(geo_arc) = snap.context_geolocation {
        if let Some(geo) = geo_arc.lock().await.clone() {
            let _ = conn_f
                .call_with_timeout(
                    Some(&fsid),
                    "Emulation.setGeolocationOverride",
                    Some(json!({
                        "latitude": geo.latitude,
                        "longitude": geo.longitude,
                        "accuracy": geo.accuracy.unwrap_or(0.0),
                    })),
                    short,
                )
                .await;
        }
    }
    if snap.has_touch {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Emulation.setTouchEmulationEnabled",
                Some(json!({ "enabled": true, "maxTouchPoints": 1 })),
                short,
            )
            .await;
    }
    if let Some(loc) = snap.worker_locale {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Emulation.setLocaleOverride",
                Some(json!({ "locale": loc })),
                short,
            )
            .await;
    }
    if let Some(ua_params) = snap.worker_ua_override {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Emulation.setUserAgentOverride",
                Some(ua_params),
                short,
            )
            .await;
    } else if let Some(ua) = snap.user_agent {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Emulation.setUserAgentOverride",
                Some(json!({ "userAgent": ua })),
                short,
            )
            .await;
    }
    if let Some(tz) = snap.worker_timezone {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Emulation.setTimezoneOverride",
                Some(json!({ "timezoneId": tz })),
                short,
            )
            .await;
    }
    if let Some(media_params) = snap.media_params {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Emulation.setEmulatedMedia",
                Some(media_params),
                short,
            )
            .await;
    }
    if snap.ignore_https_errors {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Security.setIgnoreCertificateErrors",
                Some(json!({ "ignore": true })),
                short,
            )
            .await;
    }
    if !snap.js_enabled {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Emulation.setScriptExecutionDisabled",
                Some(json!({ "value": true })),
                short,
            )
            .await;
    }
    if snap.bypass_csp {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Page.setBypassCSP",
                Some(json!({ "enabled": true })),
                short,
            )
            .await;
    }
    if snap.block_service_workers {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Network.setBypassServiceWorker",
                Some(json!({ "bypass": true })),
                short,
            )
            .await;
    }
    if snap.intercept_file_chooser {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Page.setInterceptFileChooserDialog",
                Some(json!({ "enabled": true })),
                short,
            )
            .await;
    }
    if let Some(fetch_params) = snap.active_fetch_params {
        let _ = conn_f
            .call_with_timeout(Some(&fsid), "Fetch.enable", Some(fetch_params), short)
            .await;
    }
    if !snap.exposed_names.is_empty() {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Runtime.addBinding",
                Some(json!({ "name": CDP_INTERNAL_BINDING_NAME })),
                short,
            )
            .await;
        for bname in &snap.exposed_names {
            let wrapper_js = cdp_expose_binding_wrapper_js(bname);
            let _ = conn_f
                .call_with_timeout(
                    Some(&fsid),
                    "Page.addScriptToEvaluateOnNewDocument",
                    Some(json!({ "source": wrapper_js })),
                    short,
                )
                .await;
            let _ = conn_f
                .call_with_timeout(
                    Some(&fsid),
                    "Runtime.evaluate",
                    Some(json!({
                        "expression": wrapper_js,
                        "returnByValue": true,
                    })),
                    short,
                )
                .await;
        }
    }
    if waiting {
        let _ = conn_f
            .call_with_timeout(
                Some(&fsid),
                "Runtime.runIfWaitingForDebugger",
                None,
                short,
            )
            .await;
    }
}

pub(super) fn spawn_cdp_session_event_router(
    sid: String,
    rx: mpsc::UnboundedReceiver<CdpEvent>,
    conn: Arc<CdpConnection>,
    state_arc: Arc<Mutex<PageTelemetryState>>,
    dispatchers: TelemetryMap,
    download_retry_notify: Arc<Notify>,
    shutting_down: Arc<AtomicBool>,
) {
    let fut: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
        Box::pin(cdp_session_event_router(
            sid,
            rx,
            conn,
            state_arc,
            dispatchers,
            download_retry_notify,
            shutting_down,
        ));
    tokio::spawn(fut);
}

pub(super) async fn cdp_session_event_router(
    sid: String,
    mut rx: mpsc::UnboundedReceiver<CdpEvent>,
    conn: Arc<CdpConnection>,
    state_arc: Arc<Mutex<PageTelemetryState>>,
    dispatchers: TelemetryMap,
    download_retry_notify: Arc<Notify>,
    shutting_down: Arc<AtomicBool>,
) {
    loop {
        let next_deadline = state_arc.lock().await.next_pending_extra_info_deadline();
        let ev = match next_deadline {
            Some(dl) => {
                tokio::select! {
                    maybe_ev = rx.recv() => match maybe_ev {
                        Some(ev) => ev,
                        None => break,
                    },
                    _ = tokio::time::sleep_until(dl) => {
                        let expired = state_arc
                            .lock()
                            .await
                            .take_expired_pending_extra_info(tokio::time::Instant::now());
                        for (req_id, entry) in expired {
                            emit_http_request_event(&conn, &sid, &state_arc, req_id, entry).await;
                        }
                        continue;
                    }
                }
            }
            None => match rx.recv().await {
                Some(ev) => ev,
                None => break,
            },
        };
        if shutting_down.load(Ordering::Relaxed) {
            break;
        }
        if ev.session_id.as_deref() != Some(sid.as_str()) {
            if ev.method == "Target.detachedFromTarget"
                && ev.params["sessionId"].as_str() == Some(sid.as_str())
            {
                break;
            }
            continue;
        }

        match ev.method.as_str() {
            "Page.frameNavigated" => {
                if let (Some(frame), Some(loader)) =
                    (ev.params["frame"]["id"].as_str(), ev.params["frame"]["loaderId"].as_str())
                {
                    let mut guard = state_arc.lock().await;
                    let main_frame = ev.params["frame"]["parentId"].is_null()
                        && (guard.main_cdp_session_id.is_empty()
                            || sid == guard.main_cdp_session_id);
                    guard.forget_requests_of_gone_documents(frame, Some(loader), main_frame);
                    guard.isolated_worlds.on_frame_navigated(&sid, frame);
                }
            }
            "Page.frameDetached" if ev.params["reason"].as_str() == Some("remove") => {
                if let Some(frame) = ev.params["frameId"].as_str() {
                    state_arc.lock().await.forget_requests_of_gone_documents(frame, None, false);
                }
            }
            _ => {}
        }
        match ev.method.as_str() {
            "Network.requestWillBeSent" => {
                let req_id = ev.params["requestId"].as_str().unwrap_or_default().to_string();
                let url = ev.params["request"]["url"].as_str().unwrap_or_default().to_string();
                let resource_type = ev.params["type"].as_str().unwrap_or("Other").to_string();
                let initiator_type = ev.params["initiator"]["type"].as_str().unwrap_or("");
                let is_data = url.len() >= 5 && url[..5].eq_ignore_ascii_case("data:");
                // Playwright skips `data:` URLs and automatic browser `/favicon.ico` probes
                // (`type=Other`, `initiator.type=other`), while still reporting explicit
                // `fetch('/favicon.ico')`, XHR, `<img>`, or `page.goto('/favicon.ico')`.
                let is_auto_favicon = resource_type.eq_ignore_ascii_case("other")
                    && (initiator_type.is_empty() || initiator_type.eq_ignore_ascii_case("other"))
                    && url
                        .split_once("://")
                        .and_then(|(_, rest)| rest.find('/').map(|i| &rest[i..]))
                        .map(|path_and_query| path_and_query.split(['?', '#']).next().unwrap_or(""))
                        == Some("/favicon.ico");
                if is_data || is_auto_favicon {
                    if !req_id.is_empty() {
                        state_arc.lock().await.mark_ignored_request(req_id);
                    }
                    continue;
                }
                let method = ev.params["request"]["method"].as_str().unwrap_or("GET").to_string();
                let mut request_headers = cap_headers(&ev.params["request"]["headers"]);
                let post_data = ev.params["request"]["postData"].as_str().map(cap_post_data);
                let has_post_data = post_data.is_some() || ev.params["request"]["hasPostData"].as_bool().unwrap_or(false);
                let frame_id = ev.params["frameId"].as_str().unwrap_or_default().to_string();
                let loader_id = ev.params["loaderId"].as_str().unwrap_or_default().to_string();
                let wall_time = ev.params["wallTime"].as_f64();
                let is_redirect = !ev.params["redirectResponse"].is_null();
                let redirect_has_extra_info =
                    ev.params["redirectHasExtraInfo"].as_bool().unwrap_or(false);
                if !req_id.is_empty() {
                    let mut guard = state_arc.lock().await;
                    guard.recently_expired_extra_info.remove(&req_id);
                    let frame_url = if !frame_id.is_empty() {
                        guard
                            .frame_tree
                            .get(&frame_id)
                            .map(|f| cap_chars(&f.url, MAX_FRAME_URL_CHARS))
                            .filter(|u| !u.is_empty())
                    } else {
                        None
                    }
                    .or_else(|| {
                        ev.params["documentURL"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(|s| cap_chars(s, MAX_FRAME_URL_CHARS))
                    });
                    let mut has_request_extra_info = false;
                    let mut has_response_extra_info = false;
                    let mut response_extra_headers = BTreeMap::new();
                    let headers_overridden_by_route =
                        guard.take_early_header_override(&req_id, is_redirect);
                    if !is_redirect {
                        if let Some(extra) = guard.early_request_headers.remove(&req_id) {
                            if headers_overridden_by_route && !extra.is_empty() {
                                request_headers = extra;
                            } else {
                                request_headers.extend(extra);
                            }
                            has_request_extra_info = true;
                        }
                        if let Some(extra_resp) = guard.early_response_headers.remove(&req_id) {
                            response_extra_headers.extend(extra_resp);
                            has_response_extra_info = true;
                        }
                    }
                    let rewritten_url = guard.take_early_rewrite(&req_id, is_redirect);
                    let emit_url = rewritten_url.as_ref().unwrap_or(&url).clone();

                    // A redirect reuses the CDP `requestId`. Emit the 3xx response for the
                    // previous hop and mint a distinct hop ID linked via `redirected_from_request_id`.
                    let (
                        active_hop_id,
                        redirect_count,
                        redirected_from_request_id,
                        pending_skipped_request_extra,
                        pending_skipped_response_extra,
                    ) = if is_redirect {
                        if let Some(prev_pending) = guard.pending_extra_info.remove(&req_id) {
                            let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                                prev_pending.into_telemetry_event(),
                            ));
                        }
                        if let Some(prev) = guard.in_flight.get(&req_id) {
                            let prev_hop = prev.active_hop_id.clone();
                            let prev_method = prev.method.clone();
                            let prev_url = prev
                                .rewritten_url
                                .clone()
                                .unwrap_or_else(|| prev.url.clone());
                            let prev_headers = prev.request_headers.clone();
                            let prev_resp_extra = prev.response_extra_headers.clone();
                            let prev_post = prev.post_data.clone();
                            let prev_fid = (!prev.frame_id.is_empty()).then(|| prev.frame_id.clone());
                            let prev_furl = prev.frame_url.clone();
                            let prev_redir_from = prev.redirected_from_hop_id.clone();
                            let prev_wall_time = prev.wall_time;
                            let next_count = prev.redirect_count.saturating_add(1);
                            let skip_req = prev.pending_skipped_request_extra
                                + u32::from(redirect_has_extra_info && !prev.has_request_extra_info);
                            let skip_resp = prev.pending_skipped_response_extra
                                + u32::from(redirect_has_extra_info && !prev.has_response_extra_info);
                            let redir_resp = &ev.params["redirectResponse"];
                            let redir_status =
                                redir_resp["status"].as_u64().unwrap_or(302) as u16;
                            let mut redir_detail = build_cdp_response_detail(
                                prev_headers,
                                prev_post,
                                prev_fid,
                                prev_furl,
                                prev_redir_from,
                                prev_wall_time,
                                redir_resp,
                            );
                            redir_detail.response_headers.extend(prev_resp_extra);
                            let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                                TelemetryEventKind::HttpRequest {
                                    method: prev_method,
                                    url: prev_url,
                                    status: redir_status,
                                    request_id: Some(prev_hop.clone()),
                                    detail: redir_detail,
                                },
                            ));
                            (
                                format!("{req_id}#r{next_count}"),
                                next_count,
                                Some(prev_hop),
                                skip_req,
                                skip_resp,
                            )
                        } else {
                            (req_id.clone(), 1, None, 0, 0)
                        }
                    } else {
                        (req_id.clone(), 0, None, 0, 0)
                    };

                    let fid_opt = (!frame_id.is_empty()).then(|| frame_id.clone());
                    let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                        TelemetryEventKind::RequestStarted {
                            method: method.clone(),
                            url: emit_url,
                            request_id: Some(active_hop_id.clone()),
                            resource_type: Some(resource_type.to_ascii_lowercase()),
                            detail: NetworkDetail {
                                request_headers: request_headers.clone(),
                                post_data: post_data.clone(),
                                extra: Some(Box::new(playright_protocol::NetworkDetailExtra {
                                    frame_id: fid_opt,
                                    frame_url: frame_url.clone(),
                                    redirected_from_request_id: redirected_from_request_id.clone(),
                                    request_headers_complete: has_request_extra_info.then_some(true),
                                    ..playright_protocol::NetworkDetailExtra::default()
                                })),
                                ..NetworkDetail::default()
                            },
                        },
                    ));
                    guard.in_flight.insert(
                        req_id,
                        TrackedRequest {
                            method,
                            url,
                            resource_type,
                            failed_status: None,
                            request_headers,
                            post_data,
                            has_post_data,
                            frame_id,
                            loader_id,
                            rewritten_url,
                            active_hop_id,
                            redirect_count,
                            redirected_from_hop_id: redirected_from_request_id,
                            frame_url,
                            wall_time,
                            has_request_extra_info,
                            has_response_extra_info,
                            response_extra_headers,
                            pending_skipped_request_extra,
                            pending_skipped_response_extra,
                            headers_overridden_by_route,
                        },
                    );
                }
            }
            "Network.requestWillBeSentExtraInfo" => {
                // The headers actually sent: cookies, extra headers and `route.continue` edits.
                let req_id = ev.params["requestId"].as_str().unwrap_or_default().to_string();
                if req_id.is_empty() {
                    continue;
                }
                let mut headers = cap_headers(&ev.params["headers"]);
                // Some Chromium builds report cookies in `associatedCookies` without duplicating
                // them into `headers.cookie`. Synthesize the `cookie` header from unblocked cookies.
                if !headers.contains_key("cookie") {
                    if let Some(assoc) = ev.params["associatedCookies"].as_array() {
                        let pairs: Vec<String> = assoc
                            .iter()
                            .filter(|entry| {
                                entry["blockedReasons"]
                                    .as_array()
                                    .is_none_or(|b| b.is_empty())
                            })
                            .filter_map(|entry| {
                                let c = &entry["cookie"];
                                let n = c["name"].as_str()?;
                                let v = c["value"].as_str().unwrap_or_default();
                                (!n.is_empty()).then(|| format!("{n}={v}"))
                            })
                            .collect();
                        if !pairs.is_empty() {
                            headers.insert(
                                "cookie".to_string(),
                                cap_chars(&pairs.join("; "), MAX_HEADER_VALUE),
                            );
                        }
                    }
                }
                let ready_to_emit = {
                    let mut guard = state_arc.lock().await;
                    if guard.ignored_requests.contains(&req_id) {
                        continue;
                    }
                    guard.prune_expired_recently_expired_extra_info(tokio::time::Instant::now());
                    if let Some(pending) = guard.pending_extra_info.get_mut(&req_id) {
                        // Discard late `requestWillBeSentExtraInfo` belonging to an earlier
                        // redirect hop even if `loadingFinished` already removed `in_flight`.
                        if pending.pending_skipped_request_extra > 0 {
                            pending.pending_skipped_request_extra -= 1;
                            continue;
                        }
                        if !headers.is_empty() {
                            if pending.headers_overridden_by_route {
                                pending.detail.request_headers = headers.clone();
                            } else {
                                pending.detail.request_headers.extend(headers.clone());
                            }
                        }
                        pending.got_request_extra = true;
                        let hop_id = pending.hop_id.clone();
                        let updated_headers = pending.detail.request_headers.clone();
                        let ready = if pending.got_request_extra && pending.got_response_extra {
                            guard.pending_extra_info.remove(&req_id)
                        } else {
                            None
                        };
                        guard.recently_expired_extra_info.remove(&req_id);
                        let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                            TelemetryEventKind::RequestHeadersUpdated {
                                request_id: hop_id,
                                request_headers: updated_headers,
                            },
                        ));
                        ready
                    } else if let Some(req) = guard.in_flight.get_mut(&req_id) {
                        if req.pending_skipped_request_extra > 0 {
                            req.pending_skipped_request_extra -= 1;
                            if let Some(exp) = guard.recently_expired_extra_info.get_mut(&req_id) {
                                exp.pending_skipped_request_extra =
                                    exp.pending_skipped_request_extra.saturating_sub(1);
                            }
                            continue;
                        }
                        if !headers.is_empty() {
                            if req.headers_overridden_by_route {
                                req.request_headers = headers.clone();
                            } else {
                                req.request_headers.extend(headers.clone());
                            }
                        }
                        req.has_request_extra_info = true;
                        let hop_id = req.active_hop_id.clone();
                        let updated_headers = req.request_headers.clone();
                        guard.recently_expired_extra_info.remove(&req_id);
                        if let Some(err) = guard.pending_error_bodies.get_mut(&req_id) {
                            if !headers.is_empty() {
                                if err.headers_overridden_by_route {
                                    err.detail.request_headers = headers.clone();
                                } else {
                                    err.detail.request_headers.extend(headers.clone());
                                }
                            }
                            err.got_request_extra = true;
                        }
                        let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                            TelemetryEventKind::RequestHeadersUpdated {
                                request_id: hop_id,
                                request_headers: updated_headers,
                            },
                        ));
                        None
                    } else if let Some(err) = guard.pending_error_bodies.get_mut(&req_id) {
                        if !headers.is_empty() {
                            if err.headers_overridden_by_route {
                                err.detail.request_headers = headers;
                            } else {
                                err.detail.request_headers.extend(headers);
                            }
                        }
                        err.got_request_extra = true;
                        guard.recently_expired_extra_info.remove(&req_id);
                        None
                    } else if let Some(expired) = guard.recently_expired_extra_info.get_mut(&req_id)
                    {
                        if expired.pending_skipped_request_extra > 0 {
                            expired.pending_skipped_request_extra -= 1;
                            continue;
                        }
                        if let Some(mut expired) = guard.recently_expired_extra_info.remove(&req_id)
                        {
                            if !headers.is_empty() {
                                if expired.headers_overridden_by_route {
                                    expired.request_headers = headers;
                                } else {
                                    expired.request_headers.extend(headers);
                                }
                            }
                            if !expired.hop_id.is_empty() {
                                let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                                    TelemetryEventKind::RequestHeadersUpdated {
                                        request_id: expired.hop_id,
                                        request_headers: expired.request_headers,
                                    },
                                ));
                            }
                        }
                        None
                    } else {
                        guard.stash_early_headers(req_id.clone(), headers);
                        None
                    }
                };
                if let Some(pending) = ready_to_emit {
                    emit_http_request_event(&conn, &sid, &state_arc, req_id, pending).await;
                }
            }
            "Network.responseReceivedExtraInfo" => {
                // Authoritative wire response headers (including `Set-Cookie` and raw headers).
                let req_id = ev.params["requestId"].as_str().unwrap_or_default().to_string();
                if req_id.is_empty() {
                    continue;
                }
                let extra_status = ev.params["statusCode"].as_u64().map(|s| s as u16);
                // Ignore 1xx informational responses (e.g. 100 Continue, 103 Early Hints) so they
                // neither consume redirect skip counters nor satisfy final response ExtraInfo gates.
                if extra_status.is_some_and(|s| (100..200).contains(&s)) {
                    continue;
                }
                let headers = cap_headers(&ev.params["headers"]);
                let ready_to_emit = {
                    let mut guard = state_arc.lock().await;
                    if guard.ignored_requests.contains(&req_id) {
                        continue;
                    }
                    if let Some(pending) = guard.pending_extra_info.get_mut(&req_id) {
                        // Discard late `responseReceivedExtraInfo` belonging to an earlier
                        // redirect hop even if `loadingFinished` already removed `in_flight`.
                        if pending.pending_skipped_response_extra > 0 {
                            pending.pending_skipped_response_extra -= 1;
                            continue;
                        }
                        if extra_status.is_some_and(|s| {
                            s != pending.status && !(pending.status == 200 && s == 304)
                        }) {
                            continue;
                        }
                        pending.detail.response_headers.extend(headers);
                        pending.got_response_extra = true;
                        if pending.got_request_extra && pending.got_response_extra {
                            guard.pending_extra_info.remove(&req_id)
                        } else {
                            None
                        }
                    } else if let Some(req) = guard.in_flight.get_mut(&req_id) {
                        if req.pending_skipped_response_extra > 0 {
                            req.pending_skipped_response_extra -= 1;
                            continue;
                        }
                        req.response_extra_headers.extend(headers.clone());
                        req.has_response_extra_info = true;
                        if let Some(err) = guard.pending_error_bodies.get_mut(&req_id) {
                            if extra_status.is_none_or(|s| s == err.status) {
                                err.detail.response_headers.extend(headers);
                                err.got_response_extra = true;
                            }
                        }
                        None
                    } else if let Some(err) = guard.pending_error_bodies.get_mut(&req_id) {
                        if extra_status.is_none_or(|s| s == err.status) {
                            err.detail.response_headers.extend(headers);
                            err.got_response_extra = true;
                        }
                        None
                    } else {
                        guard.stash_early_response_headers(req_id.clone(), headers);
                        None
                    }
                };
                if let Some(pending) = ready_to_emit {
                    emit_http_request_event(&conn, &sid, &state_arc, req_id, pending).await;
                }
            }
            "Network.responseReceived" => {
                let req_id = ev.params["requestId"].as_str().unwrap_or_default().to_string();
                let resp = &ev.params["response"];
                let resp_url = resp["url"].as_str().unwrap_or_default();
                if resp_url.len() >= 5 && resp_url[..5].eq_ignore_ascii_case("data:") {
                    continue;
                }
                let has_extra_info = ev.params["hasExtraInfo"].as_bool().unwrap_or(false);
                let status = resp["status"].as_u64().unwrap_or(0) as u16;
                // A body too large to be inlined in `requestWillBeSent` is fetched on demand,
                // off the router loop (it would otherwise stall every other event for up to the
                // timeout): errors fetch it when they finish, the others in a task.
                let mut guard = state_arc.lock().await;
                if guard.ignored_requests.contains(&req_id) {
                    continue;
                }
                let (
                    method,
                    mut request_headers,
                    post_data,
                    has_post_data,
                    rewritten_url,
                    hop_id,
                    frame_id,
                    frame_url,
                    redirected_from_hop_id,
                    wall_time,
                    mut got_request_extra,
                    mut got_response_extra,
                    mut response_extra_headers,
                    headers_overridden_by_route,
                ) = match guard.in_flight.get(&req_id) {
                    Some(r) => (
                        r.method.clone(),
                        r.request_headers.clone(),
                        r.post_data.clone(),
                        r.has_post_data,
                        r.rewritten_url.clone(),
                        r.active_hop_id.clone(),
                        (!r.frame_id.is_empty()).then(|| r.frame_id.clone()),
                        r.frame_url.clone(),
                        r.redirected_from_hop_id.clone(),
                        r.wall_time,
                        r.has_request_extra_info,
                        r.has_response_extra_info,
                        r.response_extra_headers.clone(),
                        r.headers_overridden_by_route,
                    ),
                    None => (
                        "GET".to_string(),
                        BTreeMap::new(),
                        None,
                        false,
                        None,
                        req_id.clone(),
                        ev.params["frameId"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string),
                        None,
                        None,
                        None,
                        false,
                        false,
                        BTreeMap::new(),
                        false,
                    ),
                };
                if let Some(extra_req) = guard.early_request_headers.remove(&req_id) {
                    if headers_overridden_by_route && !extra_req.is_empty() {
                        request_headers = extra_req;
                    } else {
                        request_headers.extend(extra_req);
                    }
                    got_request_extra = true;
                }
                if let Some(extra_resp) = guard.early_response_headers.remove(&req_id) {
                    response_extra_headers.extend(extra_resp);
                    got_response_extra = true;
                }
                let url = rewritten_url
                    .unwrap_or_else(|| resp["url"].as_str().unwrap_or_default().to_string());
                // Only a request that carries a body (not a GET/OPTIONS ...) has one to fetch.
                let needs_post_data = post_data.is_none() && has_post_data;
                let mut detail = build_cdp_response_detail(
                    request_headers,
                    post_data,
                    frame_id,
                    frame_url,
                    redirected_from_hop_id,
                    wall_time,
                    resp,
                );
                detail.response_headers.extend(response_extra_headers);
                if status >= 400 {
                    if let Some(req) = guard.in_flight.get_mut(&req_id) {
                        req.failed_status = Some(status);
                    }
                    guard.pending_error_bodies.insert(
                        req_id,
                        PendingErrorBody {
                            method,
                            url,
                            status,
                            hop_id,
                            detail,
                            has_extra_info,
                            got_request_extra,
                            got_response_extra,
                            headers_overridden_by_route,
                        },
                    );
                } else if has_extra_info && (!got_request_extra || !got_response_extra) {
                    // Chromium announced `hasExtraInfo: true` but one or both `*ExtraInfo`
                    // events have not arrived yet (common on fast localhost). Move any
                    // remaining redirect skip counters from `in_flight` into `pending_extra_info`
                    // so `loadingFinished` removing `in_flight` never drops them, and defer
                    // emitting `HttpRequest` until they arrive or `PENDING_EXTRA_INFO_TIMEOUT` elapses.
                    let (pending_skipped_request_extra, pending_skipped_response_extra) =
                        if let Some(req) = guard.in_flight.get_mut(&req_id) {
                            let s_req = std::mem::take(&mut req.pending_skipped_request_extra);
                            let s_resp = std::mem::take(&mut req.pending_skipped_response_extra);
                            (s_req, s_resp)
                        } else {
                            (0, 0)
                        };
                    let pending = PendingExtraInfoResponse {
                        cdp_session_id: sid.clone(),
                        method,
                        url,
                        status,
                        hop_id,
                        detail,
                        needs_post_data,
                        is_error: false,
                        got_request_extra,
                        got_response_extra,
                        pending_skipped_request_extra,
                        pending_skipped_response_extra,
                        headers_overridden_by_route,
                        deadline: tokio::time::Instant::now() + PENDING_EXTRA_INFO_TIMEOUT,
                    };
                    let evicted = guard.stash_pending_extra_info(req_id, pending);
                    drop(guard);
                    if let Some((old_id, old_pending)) = evicted {
                        emit_http_request_event(&conn, &sid, &state_arc, old_id, old_pending).await;
                    }
                } else {
                    drop(guard);
                    let pending = PendingExtraInfoResponse {
                        cdp_session_id: sid.clone(),
                        method,
                        url,
                        status,
                        hop_id,
                        detail,
                        needs_post_data,
                        is_error: false,
                        got_request_extra: true,
                        got_response_extra: true,
                        pending_skipped_request_extra: 0,
                        pending_skipped_response_extra: 0,
                        headers_overridden_by_route,
                        deadline: tokio::time::Instant::now(),
                    };
                    emit_http_request_event(&conn, &sid, &state_arc, req_id, pending).await;
                }
            }
            "Network.loadingFinished" => {
                let req_id = ev.params["requestId"].as_str().unwrap_or_default().to_string();
                let (ready_err, evicted_pending) = {
                    let mut guard = state_arc.lock().await;
                    if guard.ignored_requests.remove(&req_id) {
                        guard.early_request_headers.remove(&req_id);
                        guard.early_response_headers.remove(&req_id);
                        guard.early_header_overrides.remove(&req_id);
                        continue;
                    }
                    let err_info = guard.pending_error_bodies.remove(&req_id);
                    let fetch_post = err_info.is_some()
                        && guard.in_flight.get(&req_id).is_some_and(|r| r.has_post_data);
                    guard.early_request_headers.remove(&req_id);
                    guard.early_response_headers.remove(&req_id);
                    guard.early_rewrites.remove(&req_id);
                    guard.early_header_overrides.remove(&req_id);
                    guard.attempted_auth_requests.remove(&format!("proxy:{req_id}"));
                    guard.attempted_auth_requests.remove(&format!("server:{req_id}"));
                    if let Some(err) = err_info {
                        if err.has_extra_info && (!err.got_request_extra || !err.got_response_extra)
                        {
                            let (pending_skipped_request_extra, pending_skipped_response_extra) =
                                if let Some(req) = guard.in_flight.get_mut(&req_id) {
                                    (
                                        std::mem::take(&mut req.pending_skipped_request_extra),
                                        std::mem::take(&mut req.pending_skipped_response_extra),
                                    )
                                } else {
                                    (0, 0)
                                };
                            let pending = PendingExtraInfoResponse {
                                cdp_session_id: sid.clone(),
                                method: err.method,
                                url: err.url,
                                status: err.status,
                                hop_id: err.hop_id,
                                detail: err.detail,
                                needs_post_data: fetch_post,
                                is_error: true,
                                got_request_extra: err.got_request_extra,
                                got_response_extra: err.got_response_extra,
                                pending_skipped_request_extra,
                                pending_skipped_response_extra,
                                headers_overridden_by_route: err.headers_overridden_by_route,
                                deadline: tokio::time::Instant::now() + PENDING_EXTRA_INFO_TIMEOUT,
                            };
                            let evicted = guard.stash_pending_extra_info(req_id.clone(), pending);
                            (None, evicted)
                        } else {
                            let ready = PendingExtraInfoResponse {
                                cdp_session_id: sid.clone(),
                                method: err.method,
                                url: err.url,
                                status: err.status,
                                hop_id: err.hop_id,
                                detail: err.detail,
                                needs_post_data: fetch_post,
                                is_error: true,
                                got_request_extra: true,
                                got_response_extra: true,
                                pending_skipped_request_extra: 0,
                                pending_skipped_response_extra: 0,
                                headers_overridden_by_route: err.headers_overridden_by_route,
                                deadline: tokio::time::Instant::now(),
                            };
                            (Some(ready), None)
                        }
                    } else {
                        guard.in_flight.remove(&req_id);
                        (None, None)
                    }
                };
                if let Some((old_id, old_pending)) = evicted_pending {
                    emit_http_request_event(&conn, &sid, &state_arc, old_id, old_pending).await;
                }
                if let Some(err_pending) = ready_err {
                    emit_http_request_event(&conn, &sid, &state_arc, req_id, err_pending).await;
                }
            }
            "Network.loadingFailed" => {
                let req_id = ev.params["requestId"].as_str().unwrap_or_default().to_string();
                let error_text = ev.params["errorText"]
                    .as_str()
                    .unwrap_or("net::ERR_FAILED")
                    .to_string();
                let mut guard = state_arc.lock().await;
                if guard.ignored_requests.remove(&req_id) {
                    guard.early_request_headers.remove(&req_id);
                    guard.early_response_headers.remove(&req_id);
                    continue;
                }
                if let Some(pending) = guard.pending_extra_info.remove(&req_id) {
                    let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                        pending.into_telemetry_event(),
                    ));
                }
                let removed = guard.in_flight.remove(&req_id);
                guard.early_request_headers.remove(&req_id);
                guard.early_response_headers.remove(&req_id);
                guard.early_rewrites.remove(&req_id);
                guard.recently_expired_extra_info.remove(&req_id);
                guard.attempted_auth_requests.remove(&format!("proxy:{req_id}"));
                guard.attempted_auth_requests.remove(&format!("server:{req_id}"));
                let maybe_err = guard.pending_error_bodies.remove(&req_id);
                if let Some(err) = maybe_err {
                    let hop_id = removed
                        .as_ref()
                        .map(|r| r.active_hop_id.clone())
                        .unwrap_or(err.hop_id);
                    let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                        TelemetryEventKind::HttpFailure {
                            method: err.method,
                            url: err.url,
                            status: err.status,
                            body_preview: None,
                            request_id: (!hop_id.is_empty()).then_some(hop_id),
                            detail: err.detail,
                        },
                    ));
                } else if let Some(req) = removed {
                    let hop_id = req.active_hop_id;
                    if !ev.params["canceled"].as_bool().unwrap_or(false) {
                        let fid_opt = (!req.frame_id.is_empty()).then_some(req.frame_id);
                        let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                            TelemetryEventKind::RequestFailed {
                                method: req.method,
                                url: req.rewritten_url.unwrap_or(req.url),
                                error_text,
                                request_id: (!hop_id.is_empty()).then_some(hop_id),
                                detail: NetworkDetail {
                                    request_headers: req.request_headers,
                                    post_data: req.post_data,
                                    extra: Some(Box::new(playright_protocol::NetworkDetailExtra {
                                        frame_id: fid_opt,
                                        frame_url: req.frame_url,
                                        ..playright_protocol::NetworkDetailExtra::default()
                                    })),
                                    ..NetworkDetail::default()
                                },
                            },
                        ));
                    } else if !req.has_request_extra_info && !hop_id.is_empty() {
                        // Canceled (e.g. `AbortController.abort()` or `route.abort('aborted')`)
                        // before `requestWillBeSentExtraInfo` arrived: mark the buffered
                        // `RequestStarted` headers complete in-place without emitting a noisy
                        // `RequestFailed`, so `request.allHeaders()` resolves without stalling.
                        let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                            TelemetryEventKind::RequestHeadersUpdated {
                                request_id: hop_id,
                                request_headers: BTreeMap::new(),
                            },
                        ));
                    }
                }
            }
            "Log.entryAdded" => {
                let entry = &ev.params["entry"];
                let message = cap_chars(
                    entry["text"].as_str().unwrap_or_default(),
                    MAX_CONSOLE_TEXT_CHARS,
                );
                if !message.is_empty() {
                    let level_raw = entry["level"].as_str().unwrap_or("info");
                    let url = entry["url"]
                        .as_str()
                        .unwrap_or_default()
                        .chars()
                        .take(4096)
                        .collect::<String>();
                    let line_number = entry["lineNumber"].as_u64().unwrap_or(0) as u32;
                    let location = (!url.is_empty() || line_number > 0).then_some(ConsoleLocation {
                        url,
                        line_number,
                        column_number: 0,
                    });
                    let frame_origin = {
                        let guard = state_arc.lock().await;
                        if !guard.main_cdp_session_id.is_empty() && sid != guard.main_cdp_session_id
                        {
                            guard
                                .oopif_sessions
                                .get(&sid)
                                .and_then(|fid| guard.frame_tree.get(fid))
                                .and_then(|f| extract_url_origin(&f.url))
                        } else {
                            None
                        }
                    };
                    let kind = match level_raw {
                        "error" => TelemetryEventKind::ConsoleError {
                            message,
                            frame_origin,
                            args: Vec::new(),
                            location,
                        },
                        "warning" => TelemetryEventKind::ConsoleWarn {
                            message,
                            frame_origin,
                            args: Vec::new(),
                            location,
                        },
                        "verbose" => TelemetryEventKind::ConsoleInfo {
                            level: "debug".to_string(),
                            message,
                            frame_origin,
                            args: Vec::new(),
                            location,
                        },
                        other => TelemetryEventKind::ConsoleInfo {
                            level: other.to_string(),
                            message,
                            frame_origin,
                            args: Vec::new(),
                            location,
                        },
                    };
                    let _ = state_arc
                        .lock()
                        .await
                        .events_tx
                        .send(EngineRawEvent::Telemetry(kind));
                }
            }
            "Runtime.consoleAPICalled" => {
                let level = ev.params["type"].as_str().unwrap_or("log").to_string();
                let raw_args = ev.params["args"].as_array();
                let args_txt = raw_args
                    .map(|arr| {
                        arr.iter()
                            .map(format_cdp_console_arg)
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default();
                let frame_origin = {
                    let guard = state_arc.lock().await;
                    if !guard.main_cdp_session_id.is_empty() && sid != guard.main_cdp_session_id {
                        guard
                            .oopif_sessions
                            .get(&sid)
                            .and_then(|fid| guard.frame_tree.get(fid))
                            .and_then(|f| extract_url_origin(&f.url))
                    } else {
                        None
                    }
                };
                let location = extract_cdp_console_location(&ev.params);
                let all_raw_vec: Vec<Value> = raw_args.cloned().unwrap_or_default();
                if crate::isolated_world::console_args_have_object_ids(&all_raw_vec) {
                    let conn_c = Arc::clone(&conn);
                    let sid_c = sid.clone();
                    let state_c = Arc::clone(&state_arc);
                    tokio::spawn(async move {
                        let args = crate::isolated_world::extract_and_release_console_batch(
                            &conn_c,
                            &sid_c,
                            &all_raw_vec,
                        )
                        .await;
                        let kind = match level.as_str() {
                            "error" => TelemetryEventKind::ConsoleError {
                                message: args_txt,
                                frame_origin,
                                args,
                                location,
                            },
                            "warning" => TelemetryEventKind::ConsoleWarn {
                                message: args_txt,
                                frame_origin,
                                args,
                                location,
                            },
                            _ => TelemetryEventKind::ConsoleInfo {
                                level,
                                message: args_txt,
                                frame_origin,
                                args,
                                location,
                            },
                        };
                        let _ = state_c
                            .lock()
                            .await
                            .events_tx
                            .send(EngineRawEvent::Telemetry(kind));
                    });
                } else {
                    let args = crate::isolated_world::extract_and_release_console_batch(
                        &conn,
                        &sid,
                        &all_raw_vec,
                    )
                    .await;
                    let kind = match level.as_str() {
                        "error" => TelemetryEventKind::ConsoleError {
                            message: args_txt,
                            frame_origin,
                            args,
                            location,
                        },
                        "warning" => TelemetryEventKind::ConsoleWarn {
                            message: args_txt,
                            frame_origin,
                            args,
                            location,
                        },
                        _ => TelemetryEventKind::ConsoleInfo {
                            level,
                            message: args_txt,
                            frame_origin,
                            args,
                            location,
                        },
                    };
                    let _ = state_arc
                        .lock()
                        .await
                        .events_tx
                        .send(EngineRawEvent::Telemetry(kind));
                }
            }
            "Runtime.exceptionThrown" => {
                if let Some(oid) = ev.params["exceptionDetails"]["exception"]["objectId"].as_str() {
                    crate::isolated_world::spawn_release_object_ids(
                        &conn,
                        &sid,
                        vec![oid.to_string()],
                    );
                }
                let desc = ev.params["exceptionDetails"]["exception"]["description"]
                    .as_str()
                    .or_else(|| ev.params["exceptionDetails"]["text"].as_str())
                    .unwrap_or("Uncaught exception")
                    .chars()
                    .take(4096)
                    .collect::<String>();
                let _ = state_arc.lock().await.events_tx.send(EngineRawEvent::Telemetry(
                    TelemetryEventKind::UncaughtError { message: desc, frame_origin: None },
                ));
            }
            "Page.javascriptDialogOpening" => {
                let dialog_type = ev.params["type"].as_str().unwrap_or("alert").to_string();
                let accept = matches!(dialog_type.as_str(), "alert" | "beforeunload");
                let message = ev.params["message"].as_str().unwrap_or_default().to_string();
                let default_prompt = ev.params["defaultPrompt"].as_str().map(ToString::to_string);
                let intercepted = {
                    let mut guard = state_arc.lock().await;
                    let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                        TelemetryEventKind::Dialog {
                            dialog_type: dialog_type.clone(),
                            message: message.clone(),
                        },
                    ));
                    if guard.intercept_dialogs {
                        let did = format!("cdp-dlg-{}", guard.next_dialog_id);
                        guard.next_dialog_id += 1;
                        guard.pending_dialogs.push_back((did.clone(), sid.clone()));
                        guard.dialog_queue.push_back(InterceptedDialogPayload {
                            dialog_id: did,
                            dialog_type,
                            message,
                            default_value: default_prompt,
                        });
                        guard.dialog_notify.notify_one();
                        true
                    } else {
                        false
                    }
                };
                if !intercepted {
                    let conn_clone = conn.clone();
                    let sid_clone = sid.clone();
                    tokio::spawn(async move {
                        let _ = conn_clone
                            .call(
                                Some(&sid_clone),
                                "Page.handleJavaScriptDialog",
                                Some(json!({ "accept": accept })),
                            )
                            .await;
                    });
                }
            }
            "Page.javascriptDialogClosed" => {
                let mut guard = state_arc.lock().await;
                if let Some(pos) = guard.pending_dialogs.iter().position(|(_, s)| s == &sid) {
                    guard.pending_dialogs.remove(pos);
                }
            }
            "Page.fileChooserOpened" => {
                let mode = ev.params["mode"].as_str().unwrap_or("selectSingle");
                let is_multiple = mode == "selectMultiple";
                let backend_node_id = ev.params["backendNodeId"].as_i64();
                let mut guard = state_arc.lock().await;
                if guard.intercept_file_chooser {
                    let cid = format!("cdp-fc-{}", guard.next_file_chooser_id);
                    guard.next_file_chooser_id += 1;
                    while guard.file_choosers.len() >= 64 {
                        match guard.file_chooser_order.pop_front() {
                            Some(oldest) => {
                                guard.file_choosers.remove(&oldest);
                            }
                            None => break,
                        }
                    }
                    guard.file_chooser_order.push_back(cid.clone());
                    guard
                        .file_choosers
                        .insert(cid.clone(), (sid.clone(), backend_node_id));
                    guard.file_chooser_queue.push_back(InterceptedFileChooserPayload {
                        chooser_id: cid,
                        is_multiple,
                        backend_node_id,
                        selector: None,
                    });
                    guard.file_chooser_notify.notify_one();
                }
            }
            "Runtime.bindingCalled"
                if ev.params["name"].as_str() == Some(CDP_INTERNAL_BINDING_NAME) =>
            {
                if let Some(payload_str) = ev.params["payload"].as_str() {
                    if let Ok(parsed) = serde_json::from_str::<Value>(payload_str) {
                        let binding_name =
                            parsed["name"].as_str().unwrap_or_default().to_string();
                        let page_seq = parsed["seq"].as_u64().unwrap_or(0);
                        let exec_ctx_id =
                            ev.params["executionContextId"].as_i64().unwrap_or(0);
                        let args = parsed["args"].as_array().cloned().unwrap_or_default();
                        let is_main_frame = parsed["isMainFrame"].as_bool().unwrap_or(true);
                        let frame_url = parsed["frameUrl"].as_str().map(ToString::to_string);
                        let frame_name = parsed["frameName"].as_str().map(ToString::to_string);
                        let mut guard = state_arc.lock().await;
                        if guard.exposed_bindings.contains(&binding_name) {
                            let cid = format!("cdp-bind-{}", guard.next_binding_call_id);
                            guard.next_binding_call_id += 1;
                            while let Some(front) = guard.pending_binding_order.front() {
                                if !guard.pending_bindings.contains_key(front) {
                                    guard.pending_binding_order.pop_front();
                                } else {
                                    break;
                                }
                            }
                            while guard.pending_bindings.len() >= 1024 {
                                match guard.pending_binding_order.pop_front() {
                                    Some(oldest) => {
                                        guard.pending_bindings.remove(&oldest);
                                    }
                                    None => break,
                                }
                            }
                            if guard.pending_binding_order.len() > 2048 {
                                let live: HashSet<String> =
                                    guard.pending_bindings.keys().cloned().collect();
                                guard.pending_binding_order.retain(|k| live.contains(k));
                            }
                            guard.pending_binding_order.push_back(cid.clone());
                            guard
                                .pending_bindings
                                .insert(cid.clone(), (sid.clone(), exec_ctx_id, page_seq));
                            guard.binding_queue.push_back(ExposedBindingCallPayload {
                                call_id: cid,
                                name: binding_name,
                                args,
                                is_main_frame,
                                frame_url,
                                frame_name,
                            });
                            guard.binding_notify.notify_one();
                        }
                    }
                }
            }
            "Target.attachedToTarget"
                if ev.params["targetInfo"]["type"].as_str() == Some("worker") =>
            {
                if let Some(worker_sid) = ev.params["sessionId"].as_str() {
                    let url = ev.params["targetInfo"]["url"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    let waiting = ev.params["waitingForDebugger"].as_bool().unwrap_or(false);
                    let (ua_ov, loc_ov, tz_ov) = {
                        let mut guard = state_arc.lock().await;
                        if !waiting && !guard.workers.iter().any(|w| w.worker_id == worker_sid) {
                            guard.workers.push(WorkerTargetInfo {
                                worker_id: worker_sid.to_string(),
                                url: url.clone(),
                            });
                        }
                        (
                            guard.worker_ua_override.clone(),
                            guard.worker_locale.clone(),
                            guard.worker_timezone.clone(),
                        )
                    };
                    if waiting || ua_ov.is_some() || loc_ov.is_some() || tz_ov.is_some() {
                        let conn_w = Arc::clone(&conn);
                        let state_w = Arc::clone(&state_arc);
                        let wsid = worker_sid.to_string();
                        tokio::spawn(async move {
                            let short = Duration::from_millis(1500);
                            if let Some(loc) = loc_ov {
                                let _ = conn_w
                                    .call_with_timeout(
                                        Some(&wsid),
                                        "Emulation.setLocaleOverride",
                                        Some(json!({ "locale": loc })),
                                        short,
                                    )
                                    .await;
                            }
                            if let Some(ua) = ua_ov {
                                let _ = conn_w
                                    .call_with_timeout(
                                        Some(&wsid),
                                        "Emulation.setUserAgentOverride",
                                        Some(ua),
                                        short,
                                    )
                                    .await;
                            }
                            if let Some(tz) = tz_ov {
                                let _ = conn_w
                                    .call_with_timeout(
                                        Some(&wsid),
                                        "Emulation.setTimezoneOverride",
                                        Some(json!({ "timezoneId": tz })),
                                        short,
                                    )
                                    .await;
                            }
                            if waiting {
                                let _ = conn_w
                                    .call_with_timeout(
                                        Some(&wsid),
                                        "Runtime.runIfWaitingForDebugger",
                                        None,
                                        short,
                                    )
                                    .await;
                                let mut guard = state_w.lock().await;
                                if !guard.workers.iter().any(|w| w.worker_id == wsid) {
                                    guard.workers.push(WorkerTargetInfo {
                                        worker_id: wsid,
                                        url,
                                    });
                                }
                            }
                        });
                    }
                }
            }
            "Target.attachedToTarget"
                if ev.params["targetInfo"]["type"].as_str() == Some("iframe") =>
            {
                if let (Some(iframe_sid), Some(target_id)) = (
                    ev.params["sessionId"].as_str(),
                    ev.params["targetInfo"]["targetId"].as_str(),
                ) {
                    let url = ev.params["targetInfo"]["url"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    let waiting = ev.params["waitingForDebugger"].as_bool().unwrap_or(false);
                    dispatchers
                        .write()
                        .await
                        .insert(iframe_sid.to_string(), Arc::clone(&state_arc));
                    // Subscribe in the per-session demux *before* enabling domains or resuming
                    // `waitingForDebugger` (draining any early events pre-buffered by `transport`).
                    let iframe_rx = conn.subscribe_session(iframe_sid);
                    spawn_cdp_session_event_router(
                        iframe_sid.to_string(),
                        iframe_rx,
                        Arc::clone(&conn),
                        Arc::clone(&state_arc),
                        dispatchers.clone(),
                        Arc::clone(&download_retry_notify),
                        Arc::clone(&shutting_down),
                    );
                    let init_snap = {
                        let mut guard = state_arc.lock().await;
                        guard
                            .oopif_sessions
                            .insert(iframe_sid.to_string(), target_id.to_string());
                        guard.frames.insert(target_id.to_string());
                        let pending_ctx = guard.take_pending_default_context(target_id, iframe_sid);
                        if pending_ctx.is_none() {
                            guard.pending_default_contexts.remove(target_id);
                        }
                        if let Some(existing) = guard.frame_tree.get_mut(target_id) {
                            existing.cdp_session_id = iframe_sid.to_string();
                            existing.execution_context_id = pending_ctx;
                            if !url.is_empty() {
                                existing.url = url;
                            }
                        } else {
                            let order = guard.next_frame_order();
                            let parent_id = if guard.main_frame_id.is_empty() {
                                None
                            } else {
                                Some(guard.main_frame_id.clone())
                            };
                            guard.frame_tree.insert(
                                target_id.to_string(),
                                TrackedFrame {
                                    frame_id: target_id.to_string(),
                                    parent_frame_id: parent_id.clone(),
                                    name: String::new(),
                                    url: url.clone(),
                                    cdp_session_id: iframe_sid.to_string(),
                                    execution_context_id: pending_ctx,
                                    loader_id: None,
                                    attached_emitted: true,
                                    order,
                                },
                            );
                            let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                                TelemetryEventKind::FrameAttached {
                                    frame_id: target_id.to_string(),
                                    parent_frame_id: parent_id,
                                    name: String::new(),
                                    url,
                                },
                            ));
                        }
                        OopifInitSnapshot {
                            js_enabled: guard.javascript_enabled,
                            exposed_names: guard.exposed_bindings.iter().cloned().collect(),
                            active_fetch_params: guard.active_fetch_params.clone(),
                            intercept_file_chooser: guard.intercept_file_chooser,
                            has_touch: guard.has_touch,
                            ignore_https_errors: guard.ignore_https_errors,
                            user_agent: guard.user_agent.clone(),
                            worker_ua_override: guard.worker_ua_override.clone(),
                            worker_locale: guard.worker_locale.clone(),
                            worker_timezone: guard.worker_timezone.clone(),
                            media_params: guard
                                .media_emulation
                                .is_active()
                                .then(|| guard.media_emulation.cdp_params()),
                            page_init_scripts: guard.page_init_scripts.clone(),
                            context_init_scripts: guard.context_init_scripts.clone(),
                            context_extra_headers: guard.context_extra_headers.clone(),
                            page_extra_headers: guard.page_extra_headers.clone(),
                            context_offline: guard.context_offline.clone(),
                            context_geolocation: guard.context_geolocation.clone(),
                            origin_seeds: guard.origin_seeds.clone(),
                            http_credentials: guard.http_credentials.clone(),
                            bypass_csp: guard.bypass_csp,
                            block_service_workers: guard.block_service_workers,
                        }
                    };
                    download_retry_notify.notify_one();
                    tokio::spawn(initialize_oopif_session(
                        Arc::clone(&conn),
                        iframe_sid.to_string(),
                        waiting,
                        init_snap,
                    ));
                }
            }
            "Target.detachedFromTarget" => {
                if let Some(detached_sid) = ev.params["sessionId"].as_str() {
                    let was_oopif = {
                        let mut guard = state_arc.lock().await;
                        guard.workers.retain(|w| w.worker_id != detached_sid);
                        guard.isolated_worlds.on_session_detached(detached_sid);
                        guard
                            .pending_default_contexts
                            .retain(|_, (s, _)| s.as_str() != detached_sid);
                        guard.pending_dialogs.retain(|(_, s)| s != detached_sid);
                        guard.intercept_sessions.retain(|_, s| s != detached_sid);
                        guard.oopif_sessions.remove(detached_sid).is_some()
                    };
                    if was_oopif {
                        dispatchers.write().await.remove(detached_sid);
                    }
                    conn.remove_session(detached_sid);
                }
            }
            "Runtime.executionContextCreated" => {
                let ctx = &ev.params["context"];
                let is_default = ctx["auxData"]["isDefault"].as_bool().unwrap_or(false);
                if is_default {
                    if let (Some(ctx_id), Some(frame_id)) =
                        (ctx["id"].as_i64(), ctx["auxData"]["frameId"].as_str())
                    {
                        let mut guard = state_arc.lock().await;
                        if let Some(f) = guard.frame_tree.get_mut(frame_id) {
                            f.execution_context_id = Some(ctx_id);
                            f.cdp_session_id = sid.clone();
                            guard.pending_default_contexts.remove(frame_id);
                        } else {
                            guard.stash_pending_default_context(
                                frame_id.to_string(),
                                sid.clone(),
                                ctx_id,
                            );
                        }
                    }
                } else {
                    state_arc
                        .lock()
                        .await
                        .isolated_worlds
                        .on_context_created(&sid, ctx);
                }
            }
            "Runtime.executionContextDestroyed" => {
                if let Some(ctx_id) = ev.params["executionContextId"].as_i64() {
                    let mut guard = state_arc.lock().await;
                    guard.isolated_worlds.on_context_destroyed(&sid, ctx_id);
                    guard
                        .pending_default_contexts
                        .retain(|_, (s, cid)| !(s.as_str() == sid.as_str() && *cid == ctx_id));
                    for f in guard.frame_tree.values_mut() {
                        if f.cdp_session_id == sid && f.execution_context_id == Some(ctx_id) {
                            f.execution_context_id = None;
                        }
                    }
                }
            }
            "Runtime.executionContextsCleared" => {
                let mut guard = state_arc.lock().await;
                guard.isolated_worlds.on_contexts_cleared(&sid);
                guard
                    .pending_default_contexts
                    .retain(|_, (s, _)| s.as_str() != sid.as_str());
                for f in guard.frame_tree.values_mut() {
                    if f.cdp_session_id == sid {
                        f.execution_context_id = None;
                    }
                }
            }
            "Page.frameAttached" => {
                if let Some(id) = ev.params["frameId"].as_str() {
                    let parent_id = ev.params["parentFrameId"].as_str().map(ToString::to_string);
                    let mut guard = state_arc.lock().await;
                    guard.frames.insert(id.to_string());
                    let need_ctx = guard
                        .frame_tree
                        .get(id)
                        .is_none_or(|e| e.execution_context_id.is_none() && e.cdp_session_id == sid);
                    let pending_ctx = if need_ctx {
                        guard.take_pending_default_context(id, &sid)
                    } else {
                        None
                    };
                    if let Some(existing) = guard.frame_tree.get_mut(id) {
                        if parent_id.is_some() {
                            existing.parent_frame_id = parent_id.clone();
                        }
                        if existing.execution_context_id.is_none() && existing.cdp_session_id == sid {
                            existing.execution_context_id = pending_ctx;
                        }
                        if !existing.attached_emitted {
                            existing.attached_emitted = true;
                            let emit_parent = existing.parent_frame_id.clone();
                            let emit_name = existing.name.clone();
                            let emit_url = existing.url.clone();
                            let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                                TelemetryEventKind::FrameAttached {
                                    frame_id: id.to_string(),
                                    parent_frame_id: emit_parent,
                                    name: emit_name,
                                    url: emit_url,
                                },
                            ));
                        }
                    } else {
                        let order = guard.next_frame_order();
                        guard.frame_tree.insert(
                            id.to_string(),
                            TrackedFrame {
                                frame_id: id.to_string(),
                                parent_frame_id: parent_id.clone(),
                                name: String::new(),
                                url: String::new(),
                                cdp_session_id: sid.clone(),
                                execution_context_id: pending_ctx,
                                loader_id: None,
                                attached_emitted: true,
                                order,
                            },
                        );
                        let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                            TelemetryEventKind::FrameAttached {
                                frame_id: id.to_string(),
                                parent_frame_id: parent_id,
                                name: String::new(),
                                url: String::new(),
                            },
                        ));
                    }
                }
                download_retry_notify.notify_one();
            }
            // A swap (cross-process navigation) keeps the frame: only a removal prunes it.
            "Page.frameDetached" if ev.params["reason"].as_str() == Some("remove") => {
                if let Some(id) = ev.params["frameId"].as_str() {
                    let mut guard = state_arc.lock().await;
                    let removed = guard.remove_frame_subtree(id);
                    for fid in removed {
                        let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                            TelemetryEventKind::FrameDetached { frame_id: fid },
                        ));
                    }
                }
            }
            "Page.frameNavigated" => {
                // The requests of the documents this one replaced were forgotten above
                // (`forget_requests_of_gone_documents`).
                let frame_obj = &ev.params["frame"];
                if let (Some(frame_id), Some(base_url)) =
                    (frame_obj["id"].as_str(), frame_obj["url"].as_str())
                {
                    let fragment = frame_obj["urlFragment"].as_str().unwrap_or("");
                    let full_url = if fragment.is_empty() {
                        base_url.to_string()
                    } else {
                        format!("{base_url}{fragment}")
                    };
                    let parent_id_raw = frame_obj["parentId"].as_str().map(ToString::to_string);
                    let name = frame_obj["name"].as_str().unwrap_or("").to_string();
                    let loader_id = frame_obj["loaderId"].as_str().map(ToString::to_string);

                    let (is_main, seeds_arc_opt) = {
                        let mut guard = state_arc.lock().await;
                        let is_main = parent_id_raw.is_none()
                            && (guard.main_cdp_session_id.is_empty()
                                || sid == guard.main_cdp_session_id);
                        guard.frames.insert(frame_id.to_string());
                        let need_ctx = guard
                            .frame_tree
                            .get(frame_id)
                            .is_none_or(|e| e.cdp_session_id != sid || e.execution_context_id.is_none());
                        let pending_ctx = if need_ctx {
                            guard.take_pending_default_context(frame_id, &sid)
                        } else {
                            None
                        };
                        let effective_parent = if let Some(existing) = guard.frame_tree.get_mut(frame_id) {
                            if is_main {
                                existing.parent_frame_id = None;
                            } else if parent_id_raw.is_some() {
                                existing.parent_frame_id = parent_id_raw.clone();
                            }
                            existing.name = name.clone();
                            existing.url = full_url.clone();
                            if loader_id.is_some() {
                                existing.loader_id = loader_id;
                            }
                            if existing.cdp_session_id != sid {
                                existing.cdp_session_id = sid.clone();
                                existing.execution_context_id = pending_ctx;
                            } else if existing.execution_context_id.is_none() {
                                existing.execution_context_id = pending_ctx;
                            }
                            existing.parent_frame_id.clone()
                        } else {
                            let order = guard.next_frame_order();
                            guard.frame_tree.insert(
                                frame_id.to_string(),
                                TrackedFrame {
                                    frame_id: frame_id.to_string(),
                                    parent_frame_id: parent_id_raw.clone(),
                                    name: name.clone(),
                                    url: full_url.clone(),
                                    cdp_session_id: sid.clone(),
                                    execution_context_id: pending_ctx,
                                    loader_id,
                                    attached_emitted: true,
                                    order,
                                },
                            );
                            parent_id_raw.clone()
                        };
                        let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                            TelemetryEventKind::FrameNavigated {
                                frame_id: frame_id.to_string(),
                                parent_frame_id: effective_parent,
                                name,
                                url: full_url.clone(),
                            },
                        ));
                        if is_main {
                            let s = guard.origin_seeds.clone();
                            let _ = guard.events_tx.send(EngineRawEvent::FrameNavigated {
                                url: full_url.clone(),
                            });
                            (true, s)
                        } else {
                            (false, None)
                        }
                    };
                    if is_main {
                        let origin_opt = extract_url_origin(&full_url);
                        if let (Some(seeds_arc), Some(origin)) = (seeds_arc_opt, origin_opt) {
                            if let Some(entry) = seeds_arc.lock().await.remove(&origin) {
                                let conn_clone = conn.clone();
                                tokio::spawn(async move {
                                    for (target_sid, script_id) in entry.registered {
                                        let _ = conn_clone
                                            .call(
                                                Some(&target_sid),
                                                "Page.removeScriptToEvaluateOnNewDocument",
                                                Some(json!({ "identifier": script_id })),
                                            )
                                            .await;
                                    }
                                });
                            }
                        }
                    }
                }
            }
            "Page.navigatedWithinDocument" => {
                if let (Some(frame_id), Some(url)) =
                    (ev.params["frameId"].as_str(), ev.params["url"].as_str())
                {
                    let mut guard = state_arc.lock().await;
                    let (parent_id, name) = if let Some(existing) = guard.frame_tree.get_mut(frame_id) {
                        existing.url = url.to_string();
                        (existing.parent_frame_id.clone(), existing.name.clone())
                    } else {
                        (None, String::new())
                    };
                    let _ = guard.events_tx.send(EngineRawEvent::Telemetry(
                        TelemetryEventKind::FrameNavigated {
                            frame_id: frame_id.to_string(),
                            parent_frame_id: parent_id,
                            name,
                            url: url.to_string(),
                        },
                    ));
                }
            }
            "Target.targetCrashed" => {
                let reason = ev.params["status"].as_str().unwrap_or("crashed").to_string();
                let _ = state_arc
                    .lock()
                    .await
                    .events_tx
                    .send(EngineRawEvent::TargetCrashed { reason });
            }
            "Fetch.requestPaused" => {
                let intercept_id = ev.params["requestId"].as_str().unwrap_or_default().to_string();
                let is_response_stage = ev.params.get("responseStatusCode").is_some()
                    || ev.params.get("responseErrorReason").is_some();
                if is_response_stage {
                    if !intercept_id.is_empty() {
                        let replay_req = {
                            let mut guard = state_arc.lock().await;
                            guard.auth_request_meta.remove(&intercept_id);
                            guard.pending_basic_auth_response_retry.remove(&intercept_id)
                        };
                        let conn_clone = Arc::clone(&conn);
                        let sid_clone = sid.clone();
                        if let Some(req) = replay_req {
                            tokio::spawn(async move {
                                if let Some(resp) =
                                    basic_auth_replay::execute_http_basic_replay(&conn_clone, req)
                                        .await
                                {
                                    let _ = conn_clone
                                        .call(
                                            Some(&sid_clone),
                                            "Fetch.fulfillRequest",
                                            Some(basic_auth_replay::response_to_fulfill_params(
                                                intercept_id,
                                                resp,
                                            )),
                                        )
                                        .await;
                                } else {
                                    let _ = conn_clone
                                        .call(
                                            Some(&sid_clone),
                                            "Fetch.continueResponse",
                                            Some(json!({ "requestId": intercept_id })),
                                        )
                                        .await;
                                }
                            });
                        } else {
                            tokio::spawn(async move {
                                let _ = conn_clone
                                    .call(
                                        Some(&sid_clone),
                                        "Fetch.continueResponse",
                                        Some(json!({ "requestId": intercept_id })),
                                    )
                                    .await;
                            });
                        }
                    }
                    continue;
                }

                let url = ev.params["request"]["url"].as_str().unwrap_or_default().to_string();
                let method = ev.params["request"]["method"].as_str().unwrap_or("GET").to_string();
                let resource_type = ev.params["resourceType"].as_str().unwrap_or("Other").to_string();
                let has_post_data = ev.params["request"]["hasPostData"]
                    .as_bool()
                    .unwrap_or(false);
                let post_data = ev.params["request"]["postData"].as_str().map(ToString::to_string);
                let (post_data_bytes, post_data_incomplete) = if let Some(ref s) = post_data {
                    (Some(s.as_bytes().to_vec()), false)
                } else if let Some(entries) = ev.params["request"]["postDataEntries"].as_array() {
                    if entries.is_empty() {
                        (None, has_post_data)
                    } else {
                        let mut decoded = Vec::new();
                        let mut complete = true;
                        for entry in entries {
                            if let Some(b64) = entry["bytes"].as_str() {
                                if let Ok(chunk) =
                                    base64::engine::general_purpose::STANDARD.decode(b64)
                                {
                                    decoded.extend_from_slice(&chunk);
                                } else {
                                    complete = false;
                                    break;
                                }
                            } else {
                                complete = false;
                                break;
                            }
                        }
                        if complete {
                            (Some(decoded), false)
                        } else {
                            (None, true)
                        }
                    }
                } else {
                    (None, has_post_data)
                };
                let network_id = ev.params["networkId"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let mut headers = BTreeMap::new();
                if let Some(obj) = ev.params["request"]["headers"].as_object() {
                    for (k, v) in obj {
                        if let Some(vs) = v.as_str() {
                            headers.insert(k.clone(), vs.to_string());
                        }
                    }
                }
                if !intercept_id.is_empty() {
                    let mut guard = state_arc.lock().await;
                    // Capture request metadata for zero-`HttpAuthCache` HTTP Basic auth replay
                    // when `http_credentials` is active in default `send: 'unauthorized'` mode.
                    if guard
                        .http_credentials
                        .as_ref()
                        .is_some_and(|c| c.send.as_deref() != Some("always"))
                    {
                        let is_navigation = resource_type.eq_ignore_ascii_case("Document");
                        let site_origin = guard
                            .frame_tree
                            .get(&guard.main_frame_id)
                            .map(|f| f.url.as_str())
                            .filter(|u| !u.is_empty() && *u != "about:blank")
                            .and_then(extract_url_origin)
                            .or_else(|| {
                                headers
                                    .iter()
                                    .find(|(k, _)| k.eq_ignore_ascii_case("origin"))
                                    .and_then(|(_, v)| extract_url_origin(v))
                            })
                            .or_else(|| {
                                headers
                                    .iter()
                                    .find(|(k, _)| k.eq_ignore_ascii_case("referer"))
                                    .and_then(|(_, v)| extract_url_origin(v))
                            });
                        while guard.auth_request_meta.len() >= EARLY_HEADERS_MAX {
                            match guard.auth_request_meta_order.pop_front() {
                                Some(old) => {
                                    guard.auth_request_meta.remove(&old);
                                }
                                None => break,
                            }
                        }
                        guard.auth_request_meta.insert(
                            intercept_id.clone(),
                            AuthRequestMeta {
                                url: url.clone(),
                                method: method.clone(),
                                headers: headers.clone(),
                                post_data: post_data_bytes,
                                post_data_incomplete,
                                site_origin,
                                is_navigation,
                            },
                        );
                        guard.auth_request_meta_order.push_back(intercept_id.clone());
                        if guard.auth_request_meta_order.len() > EARLY_HEADERS_MAX * 4 {
                            let st = &mut *guard;
                            let live = &st.auth_request_meta;
                            st.auth_request_meta_order.retain(|k| live.contains_key(k));
                        }
                    }

                    let mut injected_auth = false;
                    if let Some(ref creds) = guard.http_credentials {
                        if creds.send.as_deref() == Some("always")
                            && creds
                                .origin
                                .as_deref()
                                .is_none_or(|o| origins_match(o, &url))
                            && !headers.keys().any(|k| k.eq_ignore_ascii_case("authorization"))
                        {
                            headers.insert(
                                "Authorization".to_string(),
                                basic_auth_header(&creds.username, &creds.password),
                            );
                            injected_auth = true;
                        }
                    }
                    // Internal pause for `httpCredentials` / `proxy` auth when either no user
                    // route handlers are active or the paused URL does not match any user pattern.
                    let matches_user_route = guard.has_user_routes
                        && guard
                            .user_route_patterns
                            .iter()
                            .any(|p| cdp_url_pattern_matches(p, &url));
                    if !matches_user_route {
                        drop(guard);
                        let mut params = json!({ "requestId": intercept_id });
                        if injected_auth {
                            let cdp_headers: Vec<Value> = headers
                                .into_iter()
                                .map(|(name, value)| json!({ "name": name, "value": value }))
                                .collect();
                            params["headers"] = json!(cdp_headers);
                        }
                        let conn_clone = Arc::clone(&conn);
                        let sid_clone = sid.clone();
                        tokio::spawn(async move {
                            let _ = conn_clone
                                .call(
                                    Some(&sid_clone),
                                    "Fetch.continueRequest",
                                    Some(params),
                                )
                                .await;
                        });
                    } else {
                        if injected_auth {
                            guard
                                .pending_auth_intercept_headers
                                .insert(intercept_id.clone(), headers.clone());
                        }
                        let frame_origin = if !guard.main_cdp_session_id.is_empty()
                            && sid != guard.main_cdp_session_id
                        {
                            guard
                                .oopif_sessions
                                .get(&sid)
                                .and_then(|fid| guard.frame_tree.get(fid))
                                .and_then(|f| extract_url_origin(&f.url))
                        } else {
                            None
                        };
                        let req_frame_id = ev.params["frameId"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string);
                        let req_frame_url = req_frame_id
                            .as_deref()
                            .and_then(|fid| guard.frame_tree.get(fid))
                            .map(|f| cap_chars(&f.url, MAX_FRAME_URL_CHARS))
                            .filter(|u| !u.is_empty());
                        let effective_req_id = network_id.as_deref().and_then(|nid| {
                            match guard.in_flight.get(nid) {
                                Some(r) => {
                                    // Avoid aliasing a new redirect hop paused before its
                                    // `requestWillBeSent` arrives to the previous hop's ID.
                                    let tracked_url = r.rewritten_url.as_deref().unwrap_or(&r.url);
                                    if tracked_url == url {
                                        Some(r.active_hop_id.clone())
                                    } else {
                                        None
                                    }
                                }
                                None => Some(nid.to_string()),
                            }
                        });
                        let payload = InterceptedRequestPayload {
                            intercept_id,
                            url,
                            method,
                            resource_type,
                            headers,
                            post_data,
                            frame_origin,
                            request_id: effective_req_id,
                            frame_id: req_frame_id,
                            frame_url: req_frame_url,
                        };
                        guard
                            .intercept_sessions
                            .insert(payload.intercept_id.clone(), sid.clone());
                        if let Some(nid) = network_id {
                            guard
                                .intercept_network_ids
                                .insert(payload.intercept_id.clone(), nid);
                        }
                        guard.intercept_queue.push_back(payload);
                        guard.intercept_notify.notify_one();
                    }
                }
            }
            "Fetch.authRequired" => {
                let request_id = ev.params["requestId"].as_str().unwrap_or_default().to_string();
                if !request_id.is_empty() {
                    let source = ev.params["authChallenge"]["source"].as_str();
                    let scheme = ev.params["authChallenge"]["scheme"]
                        .as_str()
                        .unwrap_or_default();
                    let challenge_origin = ev.params["authChallenge"]["origin"]
                        .as_str()
                        .unwrap_or_default();
                    let req_url_param = ev.params["request"]["url"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    let req_method_param = ev.params["request"]["method"]
                        .as_str()
                        .unwrap_or("GET")
                        .to_string();
                    let response = {
                        let mut guard = state_arc.lock().await;
                        let st = &mut *guard;
                        let mut record_attempt = |key: String| -> bool {
                            if st.attempted_auth_requests.contains(&key) {
                                return false;
                            }
                            while st.attempted_auth_requests.len() >= EARLY_HEADERS_MAX {
                                match st.attempted_auth_order.pop_front() {
                                    Some(old) => {
                                        st.attempted_auth_requests.remove(&old);
                                    }
                                    None => break,
                                }
                            }
                            st.attempted_auth_requests.insert(key.clone());
                            st.attempted_auth_order.push_back(key);
                            if st.attempted_auth_order.len() > EARLY_HEADERS_MAX * 4 {
                                let live = &st.attempted_auth_requests;
                                st.attempted_auth_order.retain(|k| live.contains(k));
                            }
                            true
                        };
                        // STRICTLY gate on `authChallenge.source`:
                        // - "Proxy" uses ONLY per-context proxy.{username,password}
                        // - "Server" uses ONLY http_credentials (matching origin). For HTTP Basic
                        //   auth under default `send: 'unauthorized'`, cancel native auth and
                        //   replay the request once at `Response` stage via `Fetch.fulfillRequest`
                        //   so Chromium's `net::HttpAuthCache` is NEVER populated and
                        //   `setHTTPCredentials(null)` revokes access immediately without touching
                        //   cookies.
                        // - Unknown/missing source fails closed with CancelAuth.
                        let creds_match = match source {
                            Some("Proxy") => {
                                let creds = st.proxy_credentials.clone();
                                creds.and_then(|p| {
                                    if record_attempt(format!("proxy:{request_id}")) {
                                        Some((p.0.clone(), p.1.clone()))
                                    } else {
                                        None
                                    }
                                })
                            }
                            Some("Server") => {
                                let creds = st.http_credentials.clone();
                                let meta = st.auth_request_meta.remove(&request_id);
                                let proxy_spec = st.proxy_spec.clone();
                                let browser_context_id = st.browser_context_id.clone();
                                let is_default_context = st.is_default_context;
                                creds.and_then(|c| {
                                    let req_url = if !req_url_param.is_empty() {
                                        req_url_param.clone()
                                    } else {
                                        meta.as_ref().map(|m| m.url.clone()).unwrap_or_default()
                                    };
                                    let req_method = if !req_method_param.is_empty() {
                                        req_method_param.clone()
                                    } else {
                                        meta.as_ref()
                                            .map(|m| m.method.clone())
                                            .unwrap_or_else(|| "GET".to_string())
                                    };
                                    // Fail closed on any origin mismatch between the auth challenge,
                                    // the actual request URL, and `creds.origin`.
                                    let challenge_matches_req = !req_url.is_empty()
                                        && !challenge_origin.is_empty()
                                        && origins_match(challenge_origin, &req_url);
                                    let origin_ok = match c.origin.as_deref() {
                                        None => true,
                                        Some(expected) => {
                                            origins_match(expected, challenge_origin)
                                                && (req_url.is_empty()
                                                    || origins_match(expected, &req_url))
                                        }
                                    };
                                    if !origin_ok {
                                        return None;
                                    }
                                    let can_use_meta_for_replay = match &meta {
                                        Some(m) => {
                                            !m.post_data_incomplete
                                                && (m.url.is_empty()
                                                    || origins_match(&m.url, &req_url))
                                        }
                                        None => false,
                                    };
                                    let use_http_basic_replay = scheme.eq_ignore_ascii_case("basic")
                                        && c.send.as_deref() != Some("always")
                                        && challenge_matches_req
                                        && can_use_meta_for_replay
                                        && basic_auth_replay::can_replay_http_basic(
                                            &req_url,
                                            proxy_spec.as_deref(),
                                        );
                                    if use_http_basic_replay {
                                        let m = meta.expect("verified Some above");
                                        if record_attempt(format!("server:{request_id}")) {
                                            while st.pending_basic_auth_response_retry.len()
                                                >= EARLY_HEADERS_MAX
                                            {
                                                match st
                                                    .pending_basic_auth_response_retry_order
                                                    .pop_front()
                                                {
                                                    Some(old) => {
                                                        st.pending_basic_auth_response_retry
                                                            .remove(&old);
                                                    }
                                                    None => break,
                                                }
                                            }
                                            st.pending_basic_auth_response_retry.insert(
                                                request_id.clone(),
                                                basic_auth_replay::ReplayRequest {
                                                    url: req_url,
                                                    method: req_method,
                                                    headers: m.headers,
                                                    post_data: m.post_data,
                                                    authorization_header: basic_auth_header(
                                                        &c.username,
                                                        &c.password,
                                                    ),
                                                    proxy: proxy_spec,
                                                    browser_context_id,
                                                    is_default_context,
                                                    site_origin: m.site_origin,
                                                    is_navigation: m.is_navigation,
                                                },
                                            );
                                            st.pending_basic_auth_response_retry_order
                                                .push_back(request_id.clone());
                                            if st.pending_basic_auth_response_retry_order.len()
                                                > EARLY_HEADERS_MAX * 4
                                            {
                                                let live = &st.pending_basic_auth_response_retry;
                                                st.pending_basic_auth_response_retry_order
                                                    .retain(|k| live.contains_key(k));
                                            }
                                        }
                                        // Return CancelAuth so Chromium NEVER populates
                                        // `net::HttpAuthCache`; `Response`-stage `Fetch.requestPaused`
                                        // replays the request once with `Authorization: Basic ...`
                                        // and fulfills with the upstream response.
                                        return None;
                                    }
                                    if !challenge_origin.is_empty()
                                        && !req_url.is_empty()
                                        && !origins_match(challenge_origin, &req_url)
                                    {
                                        return None;
                                    }
                                    if record_attempt(format!("server:{request_id}")) {
                                        Some((c.username, c.password))
                                    } else {
                                        None
                                    }
                                })
                            }
                            _ => None,
                        };
                        match creds_match {
                            Some((username, password)) => json!({
                                "response": "ProvideCredentials",
                                "username": username,
                                "password": password,
                            }),
                            None => json!({ "response": "CancelAuth" }),
                        }
                    };
                    let conn_clone = Arc::clone(&conn);
                    let sid_clone = sid.clone();
                    tokio::spawn(async move {
                        let _ = conn_clone
                            .call(
                                Some(&sid_clone),
                                "Fetch.continueWithAuth",
                                Some(json!({
                                    "requestId": request_id,
                                    "authChallengeResponse": response,
                                })),
                            )
                            .await;
                    });
                }
            }
            _ => {}
        }
    }
}

