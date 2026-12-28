use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use playright_daemon::config::RuntimePaths;
use playright_protocol::{
    parse_batch_step, validate_session_id, ClickOpts, Command, EngineKind, FillOpts, MouseButton,
    OpenOpts, PressOpts, ResponsePayload, ResponseStatus, SnapOpts,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::client::PersistentClient;
use crate::local_http::{
    open_in_os_browser, parse_query_params, read_http_request as read_local_http_request,
    write_http_resp, write_json_resp, ReadReqOutcome,
};

const MAX_WATCH_BODY_BYTES: usize = 2 * 1024 * 1024;
const WATCH_CONN_LIMIT: usize = 64;
const WATCH_CSP: &str = "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'";

const WATCH_HTML: &str = include_str!(concat!(env!("OUT_DIR"), "/watch.min.html"));

#[derive(Debug, Deserialize)]
struct NavigateBody {
    id: String,
    url: String,
}

#[derive(Debug, Deserialize)]
struct PressBody {
    id: String,
    key: String,
}

#[derive(Debug, Deserialize)]
struct SessionIdBody {
    id: String,
}

#[derive(Debug, Deserialize)]
struct ExportTestBody {
    id: String,
    #[serde(default)]
    name: Option<String>,
}

pub(crate) fn validate_watch_navigate_url(raw: &str) -> Result<String, String> {
    crate::explore_cmd::validate_http_url(raw).map_err(|e| e.to_string())
}

pub(crate) fn validate_watch_press_key(raw: &str) -> Result<String, String> {
    if raw.chars().any(|c| c.is_control() || c == '\0') {
        return Err("key contains invalid control characters".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err("key must be between 1 and 64 characters".to_string());
    }
    Ok(trimmed.to_string())
}

pub(crate) fn redact_json_strings(val: &Value) -> Value {
    playright_daemon::redact::redact_json_value(val, false, None, None, false)
}

fn validate_post_origin_and_ctype(
    headers: &HashMap<String, String>,
    bound_port: u16,
) -> Result<(), (&'static str, &'static str)> {
    if let Some(origin) = headers.get("origin") {
        let allowed_ip = format!("http://127.0.0.1:{bound_port}");
        let allowed_host = format!("http://localhost:{bound_port}");
        if origin != &allowed_ip && origin != &allowed_host {
            return Err(("403 Forbidden", "forbidden origin"));
        }
    }
    let ctype_ok = headers
        .get("content-type")
        .map(|c| c.trim().to_ascii_lowercase().starts_with("application/json"))
        .unwrap_or(false);
    if !ctype_ok {
        return Err((
            "415 Unsupported Media Type",
            "Content-Type must be application/json",
        ));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
struct ActionBody {
    session_id: String,
    action: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    engine: Option<String>,
    #[serde(default)]
    as_profile: Option<String>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    x: Option<f64>,
    #[serde(default)]
    y: Option<f64>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    steps: Option<Vec<String>>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    test_name: Option<String>,
}

pub async fn run_watch(paths: RuntimePaths, port: u16, no_open: bool) -> anyhow::Result<()> {
    paths.ensure_dirs()?;
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    let bound_port = listener.local_addr()?.port();
    let token = Arc::new(generate_access_token());
    let launch_url = format!("http://127.0.0.1:{bound_port}/?token={token}");

    println!("PlayRight Mission Control: {launch_url}");
    if !no_open {
        open_in_os_browser(&launch_url);
    }

    let paths = Arc::new(paths);
    let conn_sem = Arc::new(Semaphore::new(WATCH_CONN_LIMIT));
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let p = Arc::clone(&paths);
                let tok = Arc::clone(&token);
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = tokio::time::timeout(
                        Duration::from_secs(15),
                        handle_http(stream, &p, &tok, bound_port),
                    )
                    .await;
                });
            }
        }
    }
    Ok(())
}

fn generate_access_token() -> String {
    let mut buf = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        if f.read_exact(&mut buf).is_ok() {
            return buf.iter().map(|b| format!("{b:02x}")).collect();
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    format!("{:016x}{:016x}", nanos as u64, (nanos >> 64) as u64 ^ std::process::id() as u64)
}

async fn read_http_request(stream: &mut TcpStream) -> anyhow::Result<ReadReqOutcome> {
    read_local_http_request(stream, 64 * 1024, MAX_WATCH_BODY_BYTES, false).await
}

fn extract_cookie(headers: &HashMap<String, String>, name: &str) -> Option<String> {
    let raw = headers.get("cookie")?;
    for part in raw.split(';') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim() == name {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let len_eq = usize::from(ab.len() == bb.len());
    let max_len = ab.len().max(bb.len());
    let mut diff: u8 = 0;
    for i in 0..max_len {
        let x = *ab.get(i).unwrap_or(&0);
        let y = *bb.get(i).unwrap_or(&0);
        diff |= x ^ y;
    }
    len_eq == 1 && diff == 0
}

fn has_valid_header_token(headers: &HashMap<String, String>, token: &str) -> bool {
    headers
        .get("x-playright-token")
        .map(|s| constant_time_eq(s, token))
        .unwrap_or(false)
}

fn has_valid_frame_auth(headers: &HashMap<String, String>, token: &str) -> bool {
    if has_valid_header_token(headers, token) {
        return true;
    }
    if let Some(sfs) = headers.get("sec-fetch-site") {
        let sfs_l = sfs.trim().to_ascii_lowercase();
        if sfs_l != "same-origin" {
            return false;
        }
    }
    extract_cookie(headers, "pr_watch_tok")
        .map(|s| constant_time_eq(&s, token))
        .unwrap_or(false)
}

fn is_valid_profile_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.contains("..")
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

async fn handle_http(
    mut stream: TcpStream,
    paths: &RuntimePaths,
    token: &str,
    bound_port: u16,
) -> anyhow::Result<()> {
    let (method, target, headers, body) = match read_http_request(&mut stream).await? {
        ReadReqOutcome::Eof => return Ok(()),
        ReadReqOutcome::BadRequest(msg) => {
            write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
            return Ok(());
        }
        ReadReqOutcome::PayloadTooLarge => {
            write_json_resp(
                &mut stream,
                "413 Payload Too Large",
                &json!({ "error": "payload too large" }),
            )
            .await?;
            return Ok(());
        }
        ReadReqOutcome::Request {
            method,
            target,
            headers,
            body,
        } => (method, target, headers, body),
    };

    if !crate::trace_viewer::is_allowed_host_header(&headers, "127.0.0.1", bound_port) {
        write_json_resp(
            &mut stream,
            "403 Forbidden",
            &json!({ "error": "invalid Host header rejected" }),
        )
        .await?;
        return Ok(());
    }

    let (path, raw_query) = target.split_once('?').unwrap_or((target.as_str(), ""));
    let query = parse_query_params(raw_query);

    if method == "GET" && path == "/" {
        let qtok = query.get("token").map(String::as_str);
        if let Some(qt) = qtok {
            if constant_time_eq(qt, token) {
                let cookie_hdr = format!("pr_watch_tok={token}; Path=/; HttpOnly; SameSite=Strict");
                write_http_resp(
                    &mut stream,
                    "302 Found",
                    "text/plain; charset=utf-8",
                    &[
                        ("Set-Cookie", &cookie_hdr),
                        ("Location", "/"),
                        ("Cache-Control", "no-store"),
                    ],
                    b"",
                )
                .await?;
                return Ok(());
            }
            write_http_resp(
                &mut stream,
                "403 Forbidden",
                "text/plain; charset=utf-8",
                &[("Cache-Control", "no-store")],
                b"Forbidden: invalid Mission Control token.",
            )
            .await?;
            return Ok(());
        }

        let ctok = extract_cookie(&headers, "pr_watch_tok");
        match ctok.as_deref() {
            None => {
                write_http_resp(
                    &mut stream,
                    "401 Unauthorized",
                    "text/plain; charset=utf-8",
                    &[("Cache-Control", "no-store")],
                    b"Unauthorized: open PlayRight Mission Control via the tokenized URL printed in your terminal.",
                )
                .await?;
                return Ok(());
            }
            Some(c) if !constant_time_eq(c, token) => {
                write_http_resp(
                    &mut stream,
                    "403 Forbidden",
                    "text/plain; charset=utf-8",
                    &[("Cache-Control", "no-store")],
                    b"Forbidden: invalid Mission Control token.",
                )
                .await?;
                return Ok(());
            }
            Some(_) => {}
        }
        let html = WATCH_HTML.replace("__PR_TOKEN__", token);
        write_http_resp(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            &[
                ("Cache-Control", "no-store"),
                ("Content-Security-Policy", WATCH_CSP),
            ],
            html.as_bytes(),
        )
        .await?;
        return Ok(());
    }

    if (method == "GET" && path == "/api/frame") && has_valid_frame_auth(&headers, token) {
        // Allowed for same-origin <img> tags or header-authenticated requests; handled below.
    } else if !headers.contains_key("x-playright-token") {
        write_json_resp(&mut stream, "401 Unauthorized", &json!({ "error": "unauthorized" })).await?;
        return Ok(());
    } else if !has_valid_header_token(&headers, token) {
        write_json_resp(&mut stream, "403 Forbidden", &json!({ "error": "forbidden" })).await?;
        return Ok(());
    }

    let mut client = PersistentClient::new(paths.clone());

    match (method.as_str(), path) {
        ("GET", "/api/overview") => {
            let st_resp = client.send("default", Command::Status, true).await?;
            let list_resp = client.send("default", Command::ListSessions, true).await?;
            let auth_resp = client.send("default", Command::AuthList, true).await?;

            let status_val = match st_resp.data {
                Some(ResponsePayload::Status(s)) => serde_json::to_value(s)?,
                _ => Value::Null,
            };
            let sessions_val = match list_resp.data {
                Some(ResponsePayload::Sessions(list)) => serde_json::to_value(list)?,
                _ => json!([]),
            };
            let profiles_val = match auth_resp.data {
                Some(ResponsePayload::AuthList(list)) => serde_json::to_value(list)?,
                _ => json!([]),
            };

            write_json_resp(
                &mut stream,
                "200 OK",
                &json!({
                    "status": status_val,
                    "sessions": sessions_val,
                    "profiles": profiles_val,
                }),
            )
            .await?;
        }
        ("GET", "/api/session") => {
            let Some(sid) = query.get("id") else {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": "missing id" }))
                    .await?;
                return Ok(());
            };
            if let Err(msg) = validate_session_id(sid) {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
                return Ok(());
            }

            let list_resp = client.send("default", Command::ListSessions, true).await?;
            let has_frame = match list_resp.data {
                Some(ResponsePayload::Sessions(ref list)) => list
                    .iter()
                    .find(|s| s.session_id == *sid)
                    .and_then(|s| s.last_frame_path.as_ref())
                    .is_some(),
                _ => false,
            };

            let capsule_val = if has_frame {
                let snap_resp = client
                    .send(
                        sid,
                        Command::Snap(SnapOpts {
                            full_page: false,
                            raw_only: false,
                            cached: true,
                            out_path: None,
                        }),
                        true,
                    )
                    .await?;
                match snap_resp.data {
                    Some(ResponsePayload::Capsule(cap)) => serde_json::to_value(cap)?,
                    _ => Value::Null,
                }
            } else {
                Value::Null
            };

            let con_resp = client
                .send(
                    sid,
                    Command::GetConsole {
                        errors_only: false,
                        clear: false,
                        limit: 40,
                    },
                    true,
                )
                .await?;
            let net_resp = client
                .send(
                    sid,
                    Command::GetNetwork {
                        errors_only: false,
                        clear: false,
                        limit: 40,
                        since_seq: 0,
                        include_started: false,
                    },
                    true,
                )
                .await?;

            let console_val = match con_resp.data {
                Some(ResponsePayload::TelemetryList(ev)) => {
                    redact_json_strings(&serde_json::to_value(ev)?)
                }
                _ => json!([]),
            };
            let network_val = match net_resp.data {
                Some(ResponsePayload::TelemetryList(ev)) => {
                    redact_json_strings(&serde_json::to_value(ev)?)
                }
                _ => json!([]),
            };

            write_json_resp(
                &mut stream,
                "200 OK",
                &json!({
                    "capsule": capsule_val,
                    "console": console_val,
                    "network": network_val,
                }),
            )
            .await?;
        }
        ("GET", "/api/ai-prompt") => {
            let Some(sid) = query.get("id") else {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": "missing id" }))
                    .await?;
                return Ok(());
            };
            if let Err(msg) = validate_session_id(sid) {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
                return Ok(());
            }

            let list_resp = client.send("default", Command::ListSessions, true).await?;
            let session_info = match list_resp.data {
                Some(ResponsePayload::Sessions(ref list)) => {
                    list.iter().find(|s| s.session_id == *sid).cloned()
                }
                _ => None,
            };
            let Some(sess) = session_info else {
                write_json_resp(
                    &mut stream,
                    "404 Not Found",
                    &json!({ "error": format!("session not found: {sid}") }),
                )
                .await?;
                return Ok(());
            };

            let capsule_opt = if sess.last_frame_path.is_some() {
                let snap_resp = client
                    .send(
                        sid,
                        Command::Snap(SnapOpts {
                            full_page: false,
                            raw_only: false,
                            cached: true,
                            out_path: None,
                        }),
                        true,
                    )
                    .await?;
                match snap_resp.data {
                    Some(ResponsePayload::Capsule(cap)) => Some(cap),
                    _ => None,
                }
            } else {
                None
            };

            let con_resp = client
                .send(
                    sid,
                    Command::GetConsole {
                        errors_only: false,
                        clear: false,
                        limit: 20,
                    },
                    true,
                )
                .await?;
            let net_resp = client
                .send(
                    sid,
                    Command::GetNetwork {
                        errors_only: false,
                        clear: false,
                        limit: 20,
                        since_seq: 0,
                        include_started: false,
                    },
                    true,
                )
                .await?;

            use std::fmt::Write as _;
            let mut md = String::with_capacity(1024);
            let _ = writeln!(md, "# PlayRight Mission Control Debug Context\n");
            let _ = writeln!(
                md,
                "- **Session:** `{}` ({:?} · {:?})",
                sess.session_id, sess.engine, sess.state
            );
            let _ = writeln!(md, "- **URL:** `{}`", sess.url);
            if let Some(ref cap) = capsule_opt {
                if let (Some(w), Some(h)) = (cap.viewport_width, cap.viewport_height) {
                    let _ = writeln!(md, "- **Viewport:** {}x{}", w, h);
                }
                if !cap.refs.is_empty() {
                    let _ = writeln!(md, "\n## Interactive @refs (top 25)");
                    for r in cap.refs.iter().take(25) {
                        let _ = writeln!(md, "- `@{} [{}] \"{}\"`", r.ref_id, r.role, r.name);
                    }
                }
            }
            if let Some(ResponsePayload::TelemetryList(events)) = con_resp.data {
                if !events.is_empty() {
                    let _ = writeln!(md, "\n## Console Logs");
                    for ev in events.iter().rev().take(15).rev() {
                        if let Ok(v) = serde_json::to_value(&ev.kind) {
                            let typ = v.get("type").and_then(Value::as_str).unwrap_or("log");
                            let msg = v.get("message").and_then(Value::as_str).unwrap_or("");
                            let _ = writeln!(md, "- `[{typ}]` {msg}");
                        }
                    }
                }
            }
            if let Some(ResponsePayload::TelemetryList(events)) = net_resp.data {
                if !events.is_empty() {
                    let _ = writeln!(md, "\n## Network Requests");
                    for ev in events.iter().rev().take(15).rev() {
                        if let Ok(v) = serde_json::to_value(&ev.kind) {
                            let method = v.get("method").and_then(Value::as_str).unwrap_or("GET");
                            let url = v.get("url").and_then(Value::as_str).unwrap_or("");
                            let status = v
                                .get("status")
                                .and_then(Value::as_i64)
                                .map(|s| s.to_string())
                                .or_else(|| {
                                    v.get("error_text")
                                        .and_then(Value::as_str)
                                        .map(|e| format!("FAIL ({e})"))
                                })
                                .unwrap_or_else(|| "-".to_string());
                            let _ = writeln!(md, "- `{method} {status}` {url}");
                        }
                    }
                }
            }

            let redacted_md = crate::trace_viewer::redact_ai_prompt_secrets(&md);
            write_json_resp(
                &mut stream,
                "200 OK",
                &json!({
                    "markdown": redacted_md,
                    "redacted": true,
                }),
            )
            .await?;
        }
        ("GET", "/api/frame") => {
            let Some(sid) = query.get("id") else {
                write_http_resp(&mut stream, "400 Bad Request", "text/plain", &[], b"missing id")
                    .await?;
                return Ok(());
            };
            if let Err(msg) = validate_session_id(sid) {
                write_http_resp(&mut stream, "400 Bad Request", "text/plain", &[], msg.as_bytes())
                    .await?;
                return Ok(());
            }

            let list_resp = client.send("default", Command::ListSessions, true).await?;
            let frame_opt = match list_resp.data {
                Some(ResponsePayload::Sessions(list)) => list
                    .into_iter()
                    .find(|s| s.session_id == *sid)
                    .and_then(|s| s.last_frame_path),
                _ => None,
            };

            let Some(frame_path) = frame_opt else {
                write_http_resp(&mut stream, "404 Not Found", "text/plain", &[], b"no frame").await?;
                return Ok(());
            };

            let canon_root = std::fs::canonicalize(&paths.frames_dir)
                .unwrap_or_else(|_| PathBuf::from(&paths.frames_dir));
            let Ok(canon_file) = std::fs::canonicalize(&frame_path) else {
                write_http_resp(&mut stream, "404 Not Found", "text/plain", &[], b"missing frame")
                    .await?;
                return Ok(());
            };
            if !canon_file.starts_with(&canon_root) {
                write_http_resp(&mut stream, "403 Forbidden", "text/plain", &[], b"invalid frame path")
                    .await?;
                return Ok(());
            }

            let bytes = std::fs::read(&canon_file)?;
            write_http_resp(
                &mut stream,
                "200 OK",
                "image/webp",
                &[("Cache-Control", "no-store")],
                &bytes,
            )
            .await?;
        }
        ("GET", "/api/console") => {
            let Some(sid) = query.get("id") else {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": "missing id" }))
                    .await?;
                return Ok(());
            };
            if let Err(msg) = validate_session_id(sid) {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
                return Ok(());
            }
            let con_resp = client
                .send(
                    sid,
                    Command::GetConsole {
                        errors_only: false,
                        clear: false,
                        limit: 50,
                    },
                    true,
                )
                .await?;
            let events_val = match con_resp.data {
                Some(ResponsePayload::TelemetryList(ev)) => {
                    redact_json_strings(&serde_json::to_value(ev)?)
                }
                _ => json!([]),
            };
            write_json_resp(
                &mut stream,
                "200 OK",
                &json!({
                    "session_id": sid,
                    "events": events_val,
                    "redacted": true,
                }),
            )
            .await?;
        }
        ("GET", "/api/network") => {
            let Some(sid) = query.get("id") else {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": "missing id" }))
                    .await?;
                return Ok(());
            };
            if let Err(msg) = validate_session_id(sid) {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
                return Ok(());
            }
            let net_resp = client
                .send(
                    sid,
                    Command::GetNetwork {
                        errors_only: false,
                        clear: false,
                        limit: 50,
                        since_seq: 0,
                        include_started: false,
                    },
                    true,
                )
                .await?;
            let events_val = match net_resp.data {
                Some(ResponsePayload::TelemetryList(ev)) => {
                    redact_json_strings(&serde_json::to_value(ev)?)
                }
                _ => json!([]),
            };
            write_json_resp(
                &mut stream,
                "200 OK",
                &json!({
                    "session_id": sid,
                    "events": events_val,
                    "redacted": true,
                }),
            )
            .await?;
        }
        ("POST", "/api/navigate") => {
            if let Err((status, msg)) = validate_post_origin_and_ctype(&headers, bound_port) {
                write_json_resp(&mut stream, status, &json!({ "error": msg })).await?;
                return Ok(());
            }
            let req: NavigateBody = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    write_json_resp(
                        &mut stream,
                        "400 Bad Request",
                        &json!({ "error": format!("invalid JSON: {e}") }),
                    )
                    .await?;
                    return Ok(());
                }
            };
            if let Err(msg) = validate_session_id(&req.id) {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
                return Ok(());
            }
            let safe_url = match validate_watch_navigate_url(&req.url) {
                Ok(u) => u,
                Err(msg) => {
                    write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg }))
                        .await?;
                    return Ok(());
                }
            };
            let resp = client
                .send(
                    &req.id,
                    Command::Open(OpenOpts {
                        wait_until: None,
                        referer: None,
                        url: safe_url,
                        engine: None,
                        as_profile: None,
                        viewport: None,
                        snap: true,
                        strict_settle: false,
                        timeout_ms: Some(15_000),
                    }),
                    true,
                )
                .await?;
            let val = redact_json_strings(&serde_json::to_value(&resp)?);
            write_json_resp(&mut stream, "200 OK", &val).await?;
        }
        ("POST", "/api/press") => {
            if let Err((status, msg)) = validate_post_origin_and_ctype(&headers, bound_port) {
                write_json_resp(&mut stream, status, &json!({ "error": msg })).await?;
                return Ok(());
            }
            let req: PressBody = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    write_json_resp(
                        &mut stream,
                        "400 Bad Request",
                        &json!({ "error": format!("invalid JSON: {e}") }),
                    )
                    .await?;
                    return Ok(());
                }
            };
            if let Err(msg) = validate_session_id(&req.id) {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
                return Ok(());
            }
            let safe_key = match validate_watch_press_key(&req.key) {
                Ok(k) => k,
                Err(msg) => {
                    write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg }))
                        .await?;
                    return Ok(());
                }
            };
            let resp = client
                .send(
                    &req.id,
                    Command::Press(PressOpts {
                        key: safe_key,
                        target: None,
                        snap: true,
                        strict_settle: false,
                        timeout_ms: None,
                        settle_mode: None,
                    }),
                    true,
                )
                .await?;
            let val = redact_json_strings(&serde_json::to_value(&resp)?);
            write_json_resp(&mut stream, "200 OK", &val).await?;
        }
        ("POST", "/api/pin") | ("POST", "/api/unpin") => {
            if let Err((status, msg)) = validate_post_origin_and_ctype(&headers, bound_port) {
                write_json_resp(&mut stream, status, &json!({ "error": msg })).await?;
                return Ok(());
            }
            let req: SessionIdBody = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    write_json_resp(
                        &mut stream,
                        "400 Bad Request",
                        &json!({ "error": format!("invalid JSON: {e}") }),
                    )
                    .await?;
                    return Ok(());
                }
            };
            if let Err(msg) = validate_session_id(&req.id) {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
                return Ok(());
            }
            let pinned = path == "/api/pin";
            let resp = client.send(&req.id, Command::SetPinned { pinned }, true).await?;
            let val = serde_json::to_value(&resp)?;
            write_json_resp(&mut stream, "200 OK", &val).await?;
        }
        ("POST", "/api/export-test") => {
            if let Err((status, msg)) = validate_post_origin_and_ctype(&headers, bound_port) {
                write_json_resp(&mut stream, status, &json!({ "error": msg })).await?;
                return Ok(());
            }
            let req: ExportTestBody = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    write_json_resp(
                        &mut stream,
                        "400 Bad Request",
                        &json!({ "error": format!("invalid JSON: {e}") }),
                    )
                    .await?;
                    return Ok(());
                }
            };
            if let Err(msg) = validate_session_id(&req.id) {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
                return Ok(());
            }
            let resp = client
                .send(
                    &req.id,
                    Command::ExportTest {
                        output_path: None,
                        test_name: req.name,
                        include_assertions: true,
                    },
                    true,
                )
                .await?;
            if resp.status != ResponseStatus::Ok {
                let err_msg = resp
                    .error
                    .map(|e| crate::trace_viewer::redact_ai_prompt_secrets(&e.message))
                    .unwrap_or_else(|| "export failed".to_string());
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": err_msg }))
                    .await?;
                return Ok(());
            }
            let (raw_spec, step_count) = match resp.data {
                Some(ResponsePayload::ExportedTest {
                    code, step_count, ..
                }) => (code, step_count),
                _ => (String::new(), 0),
            };
            let safe_spec = crate::trace_viewer::redact_ai_prompt_secrets(&raw_spec);
            write_json_resp(
                &mut stream,
                "200 OK",
                &json!({
                    "spec": safe_spec,
                    "step_count": step_count,
                    "redacted": true,
                }),
            )
            .await?;
        }
        ("POST", "/api/action") => {
            if let Err((status, msg)) = validate_post_origin_and_ctype(&headers, bound_port) {
                write_json_resp(&mut stream, status, &json!({ "error": msg })).await?;
                return Ok(());
            }

            let act: ActionBody = match serde_json::from_slice(&body) {
                Ok(a) => a,
                Err(e) => {
                    write_json_resp(
                        &mut stream,
                        "400 Bad Request",
                        &json!({ "error": format!("invalid JSON: {e}") }),
                    )
                    .await?;
                    return Ok(());
                }
            };
            if let Err(msg) = validate_session_id(&act.session_id) {
                write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
                return Ok(());
            }

            let resp = dispatch_watch_action(&mut client, act).await?;
            let val = serde_json::to_value(&resp)?;
            write_json_resp(&mut stream, "200 OK", &val).await?;
        }
        _ => {
            write_http_resp(&mut stream, "404 Not Found", "text/plain", &[], b"not found").await?;
        }
    }

    Ok(())
}

async fn dispatch_watch_action(
    client: &mut PersistentClient,
    act: ActionBody,
) -> anyhow::Result<playright_protocol::RpcResponse> {
    let sid = act.session_id;
    let cmd = match act.action.as_str() {
        "open" => {
            let engine = match act.engine.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some("chromium") => Some(EngineKind::Chromium),
                Some("webkit") => Some(EngineKind::WebKit),
                Some("ios-safari" | "ios") => Some(EngineKind::IosSafari),
                Some(other) => anyhow::bail!("unsupported engine '{other}'"),
                None => None,
            };
            let as_profile = match act.as_profile.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(p) => {
                    if !is_valid_profile_name(p) {
                        anyhow::bail!("invalid profile name '{p}'");
                    }
                    Some(p.to_string())
                }
                None => None,
            };
            let raw_url = act
                .url
                .unwrap_or_else(|| "https://example.com".to_string());
            let safe_url = validate_watch_navigate_url(&raw_url)
                .map_err(|e| anyhow::anyhow!(e))?;
            Command::Open(OpenOpts {
                wait_until: None,
                referer: None,
                url: safe_url,
                engine,
                as_profile,
                viewport: None,
                snap: true,
                strict_settle: false,
                timeout_ms: Some(15_000),
            })
        }
        "snap" => Command::Snap(SnapOpts {
            full_page: false,
            raw_only: false,
            cached: false,
            out_path: None,
        }),
        "click_at" => {
            let x = act.x.unwrap_or(0.0);
            let y = act.y.unwrap_or(0.0);
            let click_resp = client
                .send(
                    &sid,
                    Command::MouseClickAt {
                        x,
                        y,
                        click_count: 1,
                        button: MouseButton::Left,
                    },
                    true,
                )
                .await?;
            if click_resp.status == ResponseStatus::Error {
                return Ok(click_resp);
            }
            Command::Snap(SnapOpts {
                full_page: false,
                raw_only: false,
                cached: false,
                out_path: None,
            })
        }
        "click_ref" => Command::Click(ClickOpts {
            target: act.target.unwrap_or_else(|| "@1".to_string()),
            button: MouseButton::Left,
            click_count: 1,
            force: false,
            snap: true,
            strict_settle: false,
            timeout_ms: None,
        }),
        "fill_ref" => Command::Fill(FillOpts {
            target: act.target.unwrap_or_else(|| "@1".to_string()),
            value: act.value.unwrap_or_default(),
            clear: true,
            snap: true,
            strict_settle: false,
            timeout_ms: None,
        }),
        "press" => Command::Press(PressOpts {
            key: act.key.unwrap_or_else(|| "Enter".to_string()),
            target: act.target,
            snap: true,
            strict_settle: false,
            timeout_ms: None,
            settle_mode: None,
        }),
        "do" => {
            let raw_steps = act.steps.unwrap_or_default();
            let mut parsed = Vec::with_capacity(raw_steps.len());
            for s in raw_steps {
                parsed.push(parse_batch_step(&s).map_err(|e| anyhow::anyhow!(e))?);
            }
            Command::BatchDo {
                steps: parsed,
                snap: true,
                strict_settle: false,
                timeout_ms: None,
            }
        }
        "pin" => Command::SetPinned { pinned: true },
        "unpin" => Command::SetPinned { pinned: false },
        "close" => Command::CloseSession {
            target_session: Some(sid.clone()),
            all: false,
        },
        "auth_save" => {
            let prof_name = act.name.unwrap_or_else(|| "default".to_string());
            if !is_valid_profile_name(&prof_name) {
                anyhow::bail!("invalid profile name '{prof_name}'");
            }
            Command::AuthSave { name: prof_name }
        }
        "export_test" => Command::ExportTest {
            output_path: None,
            test_name: act.test_name,
            include_assertions: true,
        },
        other => anyhow::bail!("unsupported watch action '{other}'"),
    };

    client.send(&sid, cmd, true).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_html_contains_zero_inner_html() {
        assert!(!WATCH_HTML.contains("innerHTML"));
        assert!(!WATCH_HTML.contains("outerHTML"));
        assert!(!WATCH_HTML.contains("insertAdjacentHTML"));
        assert!(WATCH_HTML.contains("Copy Spec"));
        assert!(WATCH_HTML.contains("Copy Prompt for AI"));
        assert!(WATCH_HTML.contains("data-tab=\"console\""));
        assert!(WATCH_HTML.contains("data-tab=\"network\""));
        assert!(WATCH_HTML.contains("data-tab=\"export\""));
    }

    #[test]
    fn watch_host_header_guard_blocks_dns_rebinding() {
        let mut ok = HashMap::new();
        ok.insert("host".to_string(), "127.0.0.1:9325".to_string());
        assert!(crate::trace_viewer::is_allowed_host_header(&ok, "127.0.0.1", 9325));

        let mut evil = HashMap::new();
        evil.insert("host".to_string(), "evil.rebind.example:9325".to_string());
        assert!(!crate::trace_viewer::is_allowed_host_header(&evil, "127.0.0.1", 9325));
    }

    #[test]
    fn watch_url_and_key_validation_rejects_unsafe_schemes_and_bad_keys() {
        assert!(validate_watch_navigate_url("https://example.com/app").is_ok());
        assert!(validate_watch_navigate_url("http://127.0.0.1:3000/next").is_ok());
        assert!(validate_watch_navigate_url("javascript:alert(1)").is_err());
        assert!(validate_watch_navigate_url("file:///etc/passwd").is_err());
        assert!(validate_watch_navigate_url("data:text/html,<script>alert(1)</script>").is_err());
        assert!(validate_watch_navigate_url("https://example.com/\r\nX-Injected: 1").is_err());

        assert_eq!(validate_watch_press_key("Enter").unwrap(), "Enter");
        assert!(validate_watch_press_key("").is_err());
        assert!(validate_watch_press_key("   ").is_err());
        assert!(validate_watch_press_key(&"a".repeat(65)).is_err());
        assert!(validate_watch_press_key("Enter\n").is_err());
    }

    #[test]
    fn watch_csp_header_forbids_framing_and_external_scripts() {
        assert!(WATCH_CSP.contains("default-src 'self'"));
        assert!(WATCH_CSP.contains("frame-ancestors 'none'"));
        assert!(WATCH_CSP.contains("connect-src 'self'"));
    }

    #[test]
    fn watch_redacts_secrets_in_telemetry_json() {
        let secret = concat!("super", "secret123");
        let payload = json!([
            {
                "kind": {
                    "url": format!("https://app.example.com/cb?token={secret}"),
                    "message": format!("Authorization: Bearer {secret}")
                }
            }
        ]);
        let redacted = redact_json_strings(&payload);
        let serialized = serde_json::to_string(&redacted).unwrap();
        assert!(!serialized.contains(secret), "secret leaked: {serialized}");
        assert!(serialized.contains("[REDACTED]"));
    }
}
