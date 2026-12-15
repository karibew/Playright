//! Self-contained Playwright-compatible Trace Viewer (`playright show-trace <trace.zip>`) (#65).
//!
//! Reads a `trace.zip` archive (supporting both STORE and raw DEFLATE via a pure-Rust RFC 1951
//! inflater with zip-slip and decompression-bomb guards), parses `trace.trace` and `trace.network`
//! NDJSON streams, and serves a self-contained local HTML Trace Viewer on loopback (`127.0.0.1`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context};
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::html_reporter::escape_json_for_script;

pub(crate) const DEFAULT_SHOW_TRACE_HOST: &str = "127.0.0.1";
pub(crate) const DEFAULT_SHOW_TRACE_PORT: u16 = 9324;

const TRACE_CONN_LIMIT: usize = 64;
const MAX_REQUEST_HEADER_BYTES: usize = 32 * 1024;
const TRACE_DATA_PLACEHOLDER: &str = "__PLAYRIGHT_TRACE_JSON__";

const ZIP_LOCAL_HEADER_SIG: u32 = 0x0403_4b50;
const ZIP_CENTRAL_HEADER_SIG: u32 = 0x0201_4b50;
const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP_METHOD_STORE: u16 = 0;
const ZIP_METHOD_DEFLATE: u16 = 8;

const MAX_ZIP_ENTRIES: usize = 10_000;
const MAX_ZIP_ENTRY_BYTES: usize = 64 * 1024 * 1024;
const MAX_ZIP_TOTAL_BYTES: usize = 256 * 1024 * 1024;

/// CLI options for `playright show-trace`.
#[derive(Debug, Clone)]
pub struct ShowTraceOpts {
    pub trace_path: PathBuf,
    pub host: String,
    pub port: u16,
    pub no_open: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TraceMetadata {
    pub(crate) version: u64,
    pub(crate) browser_name: String,
    pub(crate) platform: String,
    pub(crate) title: String,
    pub(crate) wall_time: u64,
    pub(crate) monotonic_time: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) viewport: Option<TraceViewport>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TraceViewport {
    pub(crate) width: u64,
    pub(crate) height: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TraceStackFrame {
    pub(crate) file: String,
    pub(crate) line: u64,
    pub(crate) column: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) function: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TraceErrorInfo {
    pub(crate) name: String,
    pub(crate) message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) stack: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TraceAction {
    pub(crate) call_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) parent_id: Option<String>,
    pub(crate) class_name: String,
    pub(crate) method: String,
    pub(crate) api_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    pub(crate) params: Value,
    pub(crate) start_time: f64,
    pub(crate) end_time: f64,
    pub(crate) duration_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) page_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<TraceErrorInfo>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) stack: Vec<TraceStackFrame>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TraceConsoleEntry {
    pub(crate) time: f64,
    pub(crate) message_type: String,
    pub(crate) text: String,
    pub(crate) url: String,
    pub(crate) line_number: u64,
    pub(crate) column_number: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TraceFrameEntry {
    pub(crate) page_id: String,
    pub(crate) sha1: String,
    pub(crate) resource_url: String,
    pub(crate) width: u64,
    pub(crate) height: u64,
    pub(crate) timestamp: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TraceSnapshotEntry {
    pub(crate) call_id: String,
    pub(crate) snapshot_name: String,
    pub(crate) page_id: String,
    pub(crate) frame_url: String,
    pub(crate) timestamp: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TraceNetworkEntry {
    pub(crate) method: String,
    pub(crate) url: String,
    pub(crate) status: i64,
    pub(crate) status_text: String,
    pub(crate) mime_type: String,
    pub(crate) size: i64,
    pub(crate) time_ms: f64,
    pub(crate) monotonic_time: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) failure_text: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TraceViewerPayload {
    pub(crate) file_name: String,
    pub(crate) metadata: TraceMetadata,
    pub(crate) actions: Vec<TraceAction>,
    pub(crate) console: Vec<TraceConsoleEntry>,
    pub(crate) frames: Vec<TraceFrameEntry>,
    pub(crate) snapshots: Vec<TraceSnapshotEntry>,
    pub(crate) network: Vec<TraceNetworkEntry>,
    pub(crate) errors: Vec<TraceErrorInfo>,
}

/// Loaded and parsed `trace.zip` archive ready to be served over HTTP.
pub(crate) struct LoadedTrace {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) payload: TraceViewerPayload,
    pub(crate) payload_json: String,
    pub(crate) viewer_html: String,
    /// Map of normalized `resources/<name>` paths to raw asset bytes.
    pub(crate) resources: BTreeMap<String, Vec<u8>>,
}

impl LoadedTrace {
    pub(crate) fn from_file(path: &Path) -> anyhow::Result<Self> {
        if !path.is_file() {
            bail!("Trace file not found: {}", path.display());
        }
        let bytes = fs::read(path)
            .with_context(|| format!("failed to read trace archive {}", path.display()))?;
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("trace.zip")
            .to_string();
        Self::from_zip_bytes(&bytes, &file_name)
    }

    pub(crate) fn from_zip_bytes(bytes: &[u8], file_name: &str) -> anyhow::Result<Self> {
        let entries = read_zip_archive(bytes)?;
        let mut trace_data: Option<&[u8]> = entries.get("trace.trace").map(Vec::as_slice);
        if trace_data.is_none() {
            for (name, data) in &entries {
                if name.ends_with(".trace") {
                    trace_data = Some(data.as_slice());
                    break;
                }
            }
        }
        let Some(trace_bytes) = trace_data else {
            bail!("ZIP archive does not contain trace.trace");
        };

        let mut network_data: Option<&[u8]> = entries.get("trace.network").map(Vec::as_slice);
        if network_data.is_none() {
            for (name, data) in &entries {
                if name.ends_with(".network") {
                    network_data = Some(data.as_slice());
                    break;
                }
            }
        }

        let mut resources = BTreeMap::new();
        for (name, data) in entries {
            if name.starts_with("resources/") {
                resources.insert(name, data);
            }
        }

        let payload = parse_trace_streams(file_name, trace_bytes, network_data.unwrap_or(&[]))?;
        let payload_json = serde_json::to_string(&payload)?;
        let safe_json = escape_json_for_script(&payload_json);
        let viewer_html = TRACE_VIEWER_HTML.replace(TRACE_DATA_PLACEHOLDER, &safe_json);

        Ok(Self {
            payload,
            payload_json,
            viewer_html,
            resources,
        })
    }
}

fn parse_trace_streams(
    file_name: &str,
    trace_bytes: &[u8],
    network_bytes: &[u8],
) -> anyhow::Result<TraceViewerPayload> {
    let trace_text = std::str::from_utf8(trace_bytes).context("trace.trace is not valid UTF-8")?;

    let mut metadata = TraceMetadata {
        version: 7,
        browser_name: "chromium".to_string(),
        platform: String::new(),
        title: file_name.to_string(),
        wall_time: 0,
        monotonic_time: 0.0,
        viewport: None,
    };

    let mut actions: Vec<TraceAction> = Vec::new();
    let mut action_index_by_id: BTreeMap<String, usize> = BTreeMap::new();
    let mut console: Vec<TraceConsoleEntry> = Vec::new();
    let mut frames: Vec<TraceFrameEntry> = Vec::new();
    let mut snapshots: Vec<TraceSnapshotEntry> = Vec::new();
    let mut errors: Vec<TraceErrorInfo> = Vec::new();

    for raw_line in trace_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
        match ev_type {
            "context-options" => {
                if let Some(v) = ev.get("version").and_then(Value::as_u64) {
                    metadata.version = v;
                }
                if let Some(b) = ev.get("browserName").and_then(Value::as_str) {
                    metadata.browser_name = b.to_string();
                }
                if let Some(p) = ev.get("platform").and_then(Value::as_str) {
                    metadata.platform = p.to_string();
                }
                if let Some(t) = ev.get("title").and_then(Value::as_str) {
                    if !t.is_empty() {
                        metadata.title = t.to_string();
                    }
                }
                if let Some(wt) = ev.get("wallTime").and_then(Value::as_u64) {
                    metadata.wall_time = wt;
                }
                if let Some(mt) = ev.get("monotonicTime").and_then(Value::as_f64) {
                    metadata.monotonic_time = mt;
                }
                if let Some(vp) = ev.get("options").and_then(|o| o.get("viewport")) {
                    if let (Some(w), Some(h)) = (
                        vp.get("width").and_then(Value::as_u64),
                        vp.get("height").and_then(Value::as_u64),
                    ) {
                        metadata.viewport = Some(TraceViewport {
                            width: w,
                            height: h,
                        });
                    }
                }
            }
            "before" => {
                let call_id = ev
                    .get("callId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let start_time = ev.get("startTime").and_then(Value::as_f64).unwrap_or(0.0);
                let class_name = ev
                    .get("class")
                    .and_then(Value::as_str)
                    .unwrap_or("Page")
                    .to_string();
                let method = ev
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let api_name = ev
                    .get("apiName")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{class_name}.{method}"));
                let parent_id = ev
                    .get("parentId")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let title = ev.get("title").and_then(Value::as_str).map(str::to_string);
                let page_id = ev.get("pageId").and_then(Value::as_str).map(str::to_string);
                let params = ev
                    .get("params")
                    .cloned()
                    .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
                let stack = ev
                    .get("stack")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|f| {
                                let file = f.get("file").and_then(Value::as_str)?.to_string();
                                let line = f.get("line").and_then(Value::as_u64).unwrap_or(0);
                                let column = f.get("column").and_then(Value::as_u64).unwrap_or(0);
                                let function = f
                                    .get("function")
                                    .and_then(Value::as_str)
                                    .map(str::to_string);
                                Some(TraceStackFrame {
                                    file,
                                    line,
                                    column,
                                    function,
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                let idx = actions.len();
                if !call_id.is_empty() {
                    action_index_by_id.insert(call_id.clone(), idx);
                }
                actions.push(TraceAction {
                    call_id,
                    parent_id,
                    class_name,
                    method,
                    api_name,
                    title,
                    params,
                    start_time,
                    end_time: start_time,
                    duration_ms: 0.0,
                    page_id,
                    error: None,
                    stack,
                });
            }
            "after" => {
                let call_id = ev.get("callId").and_then(Value::as_str).unwrap_or("");
                if let Some(&idx) = action_index_by_id.get(call_id) {
                    let end_time = ev
                        .get("endTime")
                        .and_then(Value::as_f64)
                        .unwrap_or(actions[idx].start_time);
                    actions[idx].end_time = end_time;
                    actions[idx].duration_ms = (end_time - actions[idx].start_time).max(0.0);
                    if let Some(err_val) = ev.get("error") {
                        let info = extract_error_info(err_val);
                        errors.push(info.clone());
                        actions[idx].error = Some(info);
                    }
                }
            }
            "console" => {
                let loc = ev.get("location");
                console.push(TraceConsoleEntry {
                    time: ev.get("time").and_then(Value::as_f64).unwrap_or(0.0),
                    message_type: ev
                        .get("messageType")
                        .and_then(Value::as_str)
                        .unwrap_or("log")
                        .to_string(),
                    text: ev
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    url: loc
                        .and_then(|l| l.get("url"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    line_number: loc
                        .and_then(|l| l.get("lineNumber"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    column_number: loc
                        .and_then(|l| l.get("columnNumber"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                });
            }
            "event" => {
                if ev.get("method").and_then(Value::as_str) == Some("pageError") {
                    if let Some(err_val) = ev
                        .get("params")
                        .and_then(|p| p.get("error"))
                        .and_then(|e| e.get("error").or(Some(e)))
                    {
                        let info = extract_error_info(err_val);
                        console.push(TraceConsoleEntry {
                            time: ev.get("time").and_then(Value::as_f64).unwrap_or(0.0),
                            message_type: "error".to_string(),
                            text: info.message.clone(),
                            url: String::new(),
                            line_number: 0,
                            column_number: 0,
                        });
                        errors.push(info);
                    }
                }
            }
            "screencast-frame" => {
                let sha1 = ev
                    .get("sha1")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !sha1.is_empty() {
                    frames.push(TraceFrameEntry {
                        page_id: ev
                            .get("pageId")
                            .and_then(Value::as_str)
                            .unwrap_or("page@1")
                            .to_string(),
                        resource_url: format!("/resources/{sha1}"),
                        sha1,
                        width: ev.get("width").and_then(Value::as_u64).unwrap_or(1280),
                        height: ev.get("height").and_then(Value::as_u64).unwrap_or(720),
                        timestamp: ev.get("timestamp").and_then(Value::as_f64).unwrap_or(0.0),
                    });
                }
            }
            "frame-snapshot" => {
                if let Some(snap) = ev.get("snapshot") {
                    snapshots.push(TraceSnapshotEntry {
                        call_id: snap
                            .get("callId")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        snapshot_name: snap
                            .get("snapshotName")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        page_id: snap
                            .get("pageId")
                            .and_then(Value::as_str)
                            .unwrap_or("page@1")
                            .to_string(),
                        frame_url: snap
                            .get("frameUrl")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        timestamp: snap.get("timestamp").and_then(Value::as_f64).unwrap_or(0.0),
                    });
                }
            }
            _ => {}
        }
    }

    let mut network: Vec<TraceNetworkEntry> = Vec::new();
    if !network_bytes.is_empty() {
        if let Ok(net_text) = std::str::from_utf8(network_bytes) {
            for raw_line in net_text.lines() {
                let line = raw_line.trim();
                if line.is_empty() {
                    continue;
                }
                let Ok(ev) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                if ev.get("type").and_then(Value::as_str) != Some("resource-snapshot") {
                    continue;
                }
                let Some(snap) = ev.get("snapshot") else {
                    continue;
                };
                let req = snap.get("request");
                let res = snap.get("response");
                let content = res.and_then(|r| r.get("content"));
                network.push(TraceNetworkEntry {
                    method: req
                        .and_then(|r| r.get("method"))
                        .and_then(Value::as_str)
                        .unwrap_or("GET")
                        .to_string(),
                    url: req
                        .and_then(|r| r.get("url"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    status: res
                        .and_then(|r| r.get("status"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    status_text: res
                        .and_then(|r| r.get("statusText"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    mime_type: content
                        .and_then(|c| c.get("mimeType"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    size: content
                        .and_then(|c| c.get("size"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    time_ms: snap.get("time").and_then(Value::as_f64).unwrap_or(0.0),
                    monotonic_time: snap
                        .get("_monotonicTime")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                    failure_text: res
                        .and_then(|r| r.get("_failureText"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                });
            }
        }
    }

    Ok(TraceViewerPayload {
        file_name: file_name.to_string(),
        metadata,
        actions,
        console,
        frames,
        snapshots,
        network,
        errors,
    })
}

fn extract_error_info(val: &Value) -> TraceErrorInfo {
    let inner = val.get("error").unwrap_or(val);
    TraceErrorInfo {
        name: inner
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Error")
            .to_string(),
        message: inner
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| inner.to_string()),
        stack: inner
            .get("stack")
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

// ---------------------------------------------------------------------------
// `playright show-trace` local HTTP server
// ---------------------------------------------------------------------------

pub async fn run_show_trace(opts: ShowTraceOpts) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let trace_path = if opts.trace_path.is_absolute() {
        opts.trace_path
    } else {
        cwd.join(opts.trace_path)
    };

    let loaded = Arc::new(
        tokio::task::spawn_blocking(move || LoadedTrace::from_file(&trace_path))
            .await
            .context("trace loader task failed")??,
    );

    let listener = match TcpListener::bind((opts.host.as_str(), opts.port)).await {
        Ok(l) => l,
        Err(_) if opts.port != 0 => TcpListener::bind((opts.host.as_str(), 0))
            .await
            .with_context(|| {
                format!(
                    "failed to bind trace viewer server on {} (port {} or ephemeral)",
                    opts.host, opts.port
                )
            })?,
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "failed to bind trace viewer server on {}:{}",
                    opts.host, opts.port
                )
            });
        }
    };

    let bound_port = listener.local_addr()?.port();
    let bind_url = format_host_url(&opts.host, bound_port);
    let open_url = browser_open_url(&opts.host, bound_port);

    if open_url != bind_url {
        println!(
            "\n  Serving Trace Viewer at {open_url} (listening on {bind_url}). Press Ctrl+C to quit.\n"
        );
    } else {
        println!("\n  Serving Trace Viewer at {bind_url}. Press Ctrl+C to quit.\n");
    }

    if !opts.no_open && !is_headless_or_ci() {
        open_in_os_browser(&open_url);
    }

    let conn_sem = Arc::new(Semaphore::new(TRACE_CONN_LIMIT));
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
                let trace = Arc::clone(&loaded);
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = tokio::time::timeout(
                        Duration::from_secs(15),
                        handle_trace_http(stream, &trace),
                    )
                    .await;
                });
            }
        }
    }
    Ok(())
}

async fn handle_trace_http(mut stream: TcpStream, trace: &LoadedTrace) -> anyhow::Result<()> {
    let (method, target) = match read_http_request_line(&mut stream).await? {
        ParsedRequestLine::Eof => return Ok(()),
        ParsedRequestLine::BadRequest => {
            write_http_resp(
                &mut stream,
                "400 Bad Request",
                "text/plain; charset=utf-8",
                &[],
                b"Bad Request",
                false,
            )
            .await?;
            return Ok(());
        }
        ParsedRequestLine::Valid { method, target } => (method, target),
    };

    let is_head = match method.as_str() {
        "GET" => false,
        "HEAD" => true,
        _ => {
            write_http_resp(
                &mut stream,
                "405 Method Not Allowed",
                "text/plain; charset=utf-8",
                &[],
                b"Method Not Allowed",
                false,
            )
            .await?;
            return Ok(());
        }
    };

    let raw_path = target.split('?').next().unwrap_or("/");
    let raw_path = raw_path.split('#').next().unwrap_or("/");
    let decoded = percent_decode(raw_path);

    if decoded == "/" || decoded == "/index.html" {
        return write_http_resp(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            &[],
            trace.viewer_html.as_bytes(),
            is_head,
        )
        .await;
    }

    if decoded == "/trace.json" {
        return write_http_resp(
            &mut stream,
            "200 OK",
            "application/json; charset=utf-8",
            &[],
            trace.payload_json.as_bytes(),
            is_head,
        )
        .await;
    }

    if let Some(res_rel) = decoded.strip_prefix("/resources/") {
        if let Some(safe_key) = validate_resource_subpath(res_rel) {
            if let Some(bytes) = trace.resources.get(&safe_key) {
                let ctype = mime_type_for_name(&safe_key);
                return write_http_resp(
                    &mut stream,
                    "200 OK",
                    ctype,
                    &[("Content-Security-Policy", "sandbox")],
                    bytes,
                    is_head,
                )
                .await;
            }
        }
    }

    write_http_resp(
        &mut stream,
        "404 Not Found",
        "text/plain; charset=utf-8",
        &[],
        b"Not Found",
        is_head,
    )
    .await
}

fn validate_resource_subpath(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.contains('\0') || raw.contains('\\') || raw.starts_with('/') {
        return None;
    }
    let mut clean = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return None;
        }
        clean.push(seg);
    }
    if clean.is_empty() {
        return None;
    }
    Some(format!("resources/{}", clean.join("/")))
}

fn mime_type_for_name(name: &str) -> &'static str {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "jpeg" | "jpg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "txt" | "ts" | "js" | "mjs" | "json" => "text/plain; charset=utf-8",
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn format_host_url(host: &str, port: u16) -> String {
    let stripped = host.trim_start_matches('[').trim_end_matches(']');
    if stripped.contains(':') {
        format!("http://[{stripped}]:{port}")
    } else {
        format!("http://{stripped}:{port}")
    }
}

fn browser_open_url(host: &str, port: u16) -> String {
    let stripped = host.trim_start_matches('[').trim_end_matches(']');
    if stripped == "0.0.0.0" || stripped == "::" {
        format!("http://localhost:{port}")
    } else {
        format_host_url(host, port)
    }
}

fn is_headless_or_ci() -> bool {
    let ci = std::env::var("CI")
        .is_ok_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"));
    if ci {
        return true;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let has_display = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
            || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        if !has_display {
            return true;
        }
    }
    false
}

fn open_in_os_browser(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
}

enum ParsedRequestLine {
    Eof,
    BadRequest,
    Valid { method: String, target: String },
}

async fn read_http_request_line(stream: &mut TcpStream) -> anyhow::Result<ParsedRequestLine> {
    let mut raw = Vec::with_capacity(1024);
    let mut tmp = [0u8; 2048];
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(if raw.is_empty() {
                ParsedRequestLine::Eof
            } else {
                ParsedRequestLine::BadRequest
            });
        }
        raw.extend_from_slice(&tmp[..n]);
        if raw.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if raw.len() > MAX_REQUEST_HEADER_BYTES {
            return Ok(ParsedRequestLine::BadRequest);
        }
    }
    let text = String::from_utf8_lossy(&raw);
    let Some(first_line) = text.lines().next().filter(|l| !l.trim().is_empty()) else {
        return Ok(ParsedRequestLine::BadRequest);
    };
    let mut parts = first_line.split_whitespace();
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return Ok(ParsedRequestLine::BadRequest);
    };
    if !version.starts_with("HTTP/") || parts.next().is_some() {
        return Ok(ParsedRequestLine::BadRequest);
    }
    Ok(ParsedRequestLine::Valid {
        method: method.to_string(),
        target: target.to_string(),
    })
}

async fn write_http_resp(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
    head_only: bool,
) -> anyhow::Result<()> {
    let mut hdr = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cache-Control: no-cache\r\n\
         Connection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        use std::fmt::Write as _;
        let _ = write!(&mut hdr, "{k}: {v}\r\n");
    }
    hdr.push_str("\r\n");
    stream.write_all(hdr.as_bytes()).await?;
    if !head_only {
        stream.write_all(body).await?;
    }
    Ok(())
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// Pure-Rust ZIP reader (STORE + raw DEFLATE RFC 1951, CRC-32, zip-slip & bomb guards)
// ---------------------------------------------------------------------------

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn read_u16_le(buf: &[u8], off: usize) -> anyhow::Result<u16> {
    let slice = buf
        .get(off..off + 2)
        .context("unexpected end of ZIP archive")?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(buf: &[u8], off: usize) -> anyhow::Result<u32> {
    let slice = buf
        .get(off..off + 4)
        .context("unexpected end of ZIP archive")?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Validates and normalizes a ZIP entry path, rejecting zip-slip traversal, NUL bytes,
/// absolute paths, and Windows drive prefixes.
pub(crate) fn validate_zip_entry_name(raw_name: &str) -> anyhow::Result<String> {
    if raw_name.is_empty() || raw_name.contains('\0') {
        bail!("invalid ZIP entry path: empty or contains NUL");
    }
    let normalized = raw_name.replace('\\', "/");
    if normalized.starts_with('/') {
        bail!("invalid ZIP entry path (absolute): {raw_name}");
    }
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        bail!("invalid ZIP entry path (drive prefix): {raw_name}");
    }
    let mut clean = Vec::new();
    for seg in normalized.split('/') {
        if seg == ".." {
            bail!("invalid ZIP entry path (traversal): {raw_name}");
        }
        if seg.is_empty() || seg == "." {
            continue;
        }
        clean.push(seg);
    }
    if clean.is_empty() {
        bail!("invalid ZIP entry path (empty): {raw_name}");
    }
    Ok(clean.join("/"))
}

pub(crate) fn read_zip_archive(buf: &[u8]) -> anyhow::Result<BTreeMap<String, Vec<u8>>> {
    if buf.len() < 22 {
        bail!("file is too small to be a ZIP archive");
    }

    let min_eocd_pos = buf.len().saturating_sub(22 + 65_535);
    let mut eocd_pos = None;
    for pos in (min_eocd_pos..=buf.len() - 22).rev() {
        if read_u32_le(buf, pos)? == ZIP_EOCD_SIG {
            let comment_len = usize::from(read_u16_le(buf, pos + 20)?);
            if pos + 22 + comment_len == buf.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd_pos = eocd_pos.context("missing ZIP end-of-central-directory record")?;
    let entry_count = usize::from(read_u16_le(buf, eocd_pos + 10)?);
    let cd_size = read_u32_le(buf, eocd_pos + 12)? as usize;
    let cd_offset = read_u32_le(buf, eocd_pos + 16)? as usize;

    if entry_count == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
        bail!("unsupported ZIP64 archive");
    }
    if entry_count > MAX_ZIP_ENTRIES {
        bail!("ZIP archive exceeds maximum entry count ({MAX_ZIP_ENTRIES})");
    }
    let cd_end = cd_offset
        .checked_add(cd_size)
        .filter(|&end| end <= eocd_pos)
        .context("corrupt ZIP central directory bounds")?;

    let mut result = BTreeMap::new();
    let mut total_decompressed = 0usize;
    let mut pos = cd_offset;

    for _ in 0..entry_count {
        let header_end = pos
            .checked_add(46)
            .filter(|&e| e <= cd_end)
            .context("corrupt ZIP central directory header")?;
        if read_u32_le(buf, pos)? != ZIP_CENTRAL_HEADER_SIG {
            bail!("corrupt ZIP central directory header");
        }
        let method = read_u16_le(buf, pos + 10)?;
        let expected_crc = read_u32_le(buf, pos + 16)?;
        let comp_size = read_u32_le(buf, pos + 20)? as usize;
        let uncomp_size = read_u32_le(buf, pos + 24)? as usize;
        let name_len = usize::from(read_u16_le(buf, pos + 28)?);
        let extra_len = usize::from(read_u16_le(buf, pos + 30)?);
        let comment_len = usize::from(read_u16_le(buf, pos + 32)?);
        let local_offset = read_u32_le(buf, pos + 42)? as usize;

        if comp_size == 0xFFFF_FFFF || uncomp_size == 0xFFFF_FFFF || local_offset == 0xFFFF_FFFF {
            bail!("unsupported ZIP64 entry");
        }

        let name_end = header_end
            .checked_add(name_len)
            .filter(|&e| e <= cd_end)
            .context("truncated ZIP central directory entry")?;
        let next_pos = name_end
            .checked_add(extra_len)
            .and_then(|e| e.checked_add(comment_len))
            .filter(|&e| e <= cd_end)
            .context("truncated ZIP central directory entry")?;
        let raw_name = String::from_utf8_lossy(&buf[header_end..name_end]).to_string();
        pos = next_pos;

        if raw_name.ends_with('/') {
            continue;
        }
        let safe_name = validate_zip_entry_name(&raw_name)?;

        if uncomp_size > MAX_ZIP_ENTRY_BYTES {
            bail!("ZIP entry '{safe_name}' exceeds max entry size ({MAX_ZIP_ENTRY_BYTES} bytes)");
        }
        if total_decompressed
            .checked_add(uncomp_size)
            .is_none_or(|t| t > MAX_ZIP_TOTAL_BYTES)
        {
            bail!("ZIP archive exceeds max total decompressed size ({MAX_ZIP_TOTAL_BYTES} bytes)");
        }

        let local_hdr_end = local_offset
            .checked_add(30)
            .filter(|&e| e <= buf.len())
            .with_context(|| format!("corrupt ZIP local file header for '{safe_name}'"))?;
        if read_u32_le(buf, local_offset)? != ZIP_LOCAL_HEADER_SIG {
            bail!("corrupt ZIP local file header for '{safe_name}'");
        }
        let local_name_len = usize::from(read_u16_le(buf, local_offset + 26)?);
        let local_extra_len = usize::from(read_u16_le(buf, local_offset + 28)?);
        let data_start = local_hdr_end
            .checked_add(local_name_len)
            .and_then(|e| e.checked_add(local_extra_len))
            .context("ZIP entry payload offset overflow")?;
        let data_end = data_start
            .checked_add(comp_size)
            .context("ZIP entry payload offset overflow")?;
        let comp_slice = buf
            .get(data_start..data_end)
            .with_context(|| format!("truncated ZIP payload for '{safe_name}'"))?;

        let raw = match method {
            ZIP_METHOD_STORE => {
                if comp_size != uncomp_size {
                    bail!("corrupt STORE ZIP entry '{safe_name}': size mismatch");
                }
                comp_slice.to_vec()
            }
            ZIP_METHOD_DEFLATE => {
                let remaining_budget = MAX_ZIP_TOTAL_BYTES.saturating_sub(total_decompressed);
                let max_out = MAX_ZIP_ENTRY_BYTES.min(remaining_budget);
                inflate_raw(comp_slice, max_out)
                    .with_context(|| format!("failed to decompress ZIP entry '{safe_name}'"))?
            }
            other => {
                bail!("unsupported ZIP compression method {other} for '{safe_name}'");
            }
        };

        if raw.len() != uncomp_size {
            bail!(
                "ZIP entry '{safe_name}' size mismatch (expected {uncomp_size}, got {})",
                raw.len()
            );
        }
        total_decompressed = total_decompressed
            .checked_add(raw.len())
            .filter(|&t| t <= MAX_ZIP_TOTAL_BYTES)
            .context("ZIP archive exceeds max total decompressed size")?;

        let actual_crc = crc32_ieee(&raw);
        if (expected_crc != 0 || !raw.is_empty()) && actual_crc != expected_crc {
            bail!(
                "CRC-32 mismatch for '{safe_name}' (expected {expected_crc:#010x}, got {actual_crc:#010x})"
            );
        }

        result.insert(safe_name, raw);
    }

    Ok(result)
}

// ---------------------------------------------------------------------------
// Pure-Rust RFC 1951 raw DEFLATE inflater
// ---------------------------------------------------------------------------

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bit_buf: u64,
    bit_len: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            bit_buf: 0,
            bit_len: 0,
        }
    }

    fn ensure_bits(&mut self, n: u32) -> anyhow::Result<()> {
        while self.bit_len < n {
            let Some(&b) = self.data.get(self.pos) else {
                bail!("unexpected end of DEFLATE stream");
            };
            self.pos += 1;
            self.bit_buf |= u64::from(b) << self.bit_len;
            self.bit_len += 8;
        }
        Ok(())
    }

    fn read_bits(&mut self, n: u32) -> anyhow::Result<u32> {
        if n == 0 {
            return Ok(0);
        }
        self.ensure_bits(n)?;
        let mask = (1u64 << n) - 1;
        let val = (self.bit_buf & mask) as u32;
        self.bit_buf >>= n;
        self.bit_len -= n;
        Ok(val)
    }

    fn align_byte(&mut self) {
        let rem = self.bit_len % 8;
        if rem > 0 {
            self.bit_buf >>= rem;
            self.bit_len -= rem;
        }
    }

    fn read_aligned_byte(&mut self) -> anyhow::Result<u8> {
        if self.bit_len >= 8 {
            let b = (self.bit_buf & 0xFF) as u8;
            self.bit_buf >>= 8;
            self.bit_len -= 8;
            return Ok(b);
        }
        let Some(&b) = self.data.get(self.pos) else {
            bail!("unexpected end of DEFLATE stream");
        };
        self.pos += 1;
        Ok(b)
    }

    fn read_aligned_u16_le(&mut self) -> anyhow::Result<u16> {
        let lo = self.read_aligned_byte()?;
        let hi = self.read_aligned_byte()?;
        Ok(u16::from_le_bytes([lo, hi]))
    }
}

struct HuffmanTable {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl HuffmanTable {
    fn build(lengths: &[u8]) -> anyhow::Result<Self> {
        let mut counts = [0u16; 16];
        for &len in lengths {
            if usize::from(len) > 15 {
                bail!("invalid DEFLATE Huffman code length {len}");
            }
            if len > 0 {
                counts[usize::from(len)] = counts[usize::from(len)]
                    .checked_add(1)
                    .context("Huffman code count overflow")?;
            }
        }
        let mut left: i32 = 1;
        for bits in 1..=15 {
            left <<= 1;
            left -= i32::from(counts[bits]);
            if left < 0 {
                bail!("oversubscribed DEFLATE Huffman tree");
            }
        }
        let total: usize = counts.iter().map(|&c| usize::from(c)).sum();
        let mut offsets = [0usize; 16];
        let mut acc = 0usize;
        for bits in 1..=15 {
            offsets[bits] = acc;
            acc += usize::from(counts[bits]);
        }
        let mut symbols = vec![0u16; total];
        for (sym, &len) in lengths.iter().enumerate() {
            if len > 0 {
                let idx = offsets[usize::from(len)];
                symbols[idx] = u16::try_from(sym).context("Huffman symbol overflow")?;
                offsets[usize::from(len)] = idx + 1;
            }
        }
        Ok(Self { counts, symbols })
    }

    fn decode(&self, reader: &mut BitReader<'_>) -> anyhow::Result<u16> {
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: i32 = 0;
        for len in 1..=15 {
            code |= reader.read_bits(1)? as i32;
            let count = i32::from(self.counts[len]);
            if code - count < first {
                let sym_idx = (index + (code - first)) as usize;
                return self
                    .symbols
                    .get(sym_idx)
                    .copied()
                    .context("invalid DEFLATE Huffman symbol index");
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        bail!("invalid DEFLATE Huffman code")
    }
}

const CODE_LEN_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

const LEN_BASE: [usize; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];

const LEN_EXTRA: [u32; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

const DIST_BASE: [usize; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];

const DIST_EXTRA: [u32; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn fixed_huffman_tables() -> anyhow::Result<(HuffmanTable, HuffmanTable)> {
    let mut lit_lens = [0u8; 288];
    for b in &mut lit_lens[0..=143] {
        *b = 8;
    }
    for b in &mut lit_lens[144..=255] {
        *b = 9;
    }
    for b in &mut lit_lens[256..=279] {
        *b = 7;
    }
    for b in &mut lit_lens[280..=287] {
        *b = 8;
    }
    let dist_lens = [5u8; 32];
    Ok((
        HuffmanTable::build(&lit_lens)?,
        HuffmanTable::build(&dist_lens)?,
    ))
}

fn read_dynamic_huffman_tables(
    reader: &mut BitReader<'_>,
) -> anyhow::Result<(HuffmanTable, HuffmanTable)> {
    let hlit = reader.read_bits(5)? as usize + 257;
    let hdist = reader.read_bits(5)? as usize + 1;
    let hclen = reader.read_bits(4)? as usize + 4;
    if hlit > 286 || hdist > 32 {
        bail!("invalid DEFLATE dynamic Huffman header counts");
    }

    let mut cl_lengths = [0u8; 19];
    for &idx in CODE_LEN_ORDER.iter().take(hclen) {
        cl_lengths[idx] = reader.read_bits(3)? as u8;
    }
    let cl_table = HuffmanTable::build(&cl_lengths)?;

    let total = hlit + hdist;
    let mut lengths = Vec::with_capacity(total);
    while lengths.len() < total {
        let sym = cl_table.decode(reader)?;
        match sym {
            0..=15 => lengths.push(sym as u8),
            16 => {
                let Some(&prev) = lengths.last() else {
                    bail!("DEFLATE repeat-previous with no preceding length");
                };
                let rep = reader.read_bits(2)? as usize + 3;
                if lengths.len() + rep > total {
                    bail!("DEFLATE code length overflow");
                }
                lengths.resize(lengths.len() + rep, prev);
            }
            17 => {
                let rep = reader.read_bits(3)? as usize + 3;
                if lengths.len() + rep > total {
                    bail!("DEFLATE zero length overflow");
                }
                lengths.resize(lengths.len() + rep, 0);
            }
            18 => {
                let rep = reader.read_bits(7)? as usize + 11;
                if lengths.len() + rep > total {
                    bail!("DEFLATE zero length overflow");
                }
                lengths.resize(lengths.len() + rep, 0);
            }
            _ => bail!("invalid DEFLATE code-length symbol {sym}"),
        }
    }

    let litlen = HuffmanTable::build(&lengths[..hlit])?;
    let dist = HuffmanTable::build(&lengths[hlit..])?;
    Ok((litlen, dist))
}

fn inflate_raw(input: &[u8], max_output: usize) -> anyhow::Result<Vec<u8>> {
    let mut reader = BitReader::new(input);
    let mut out = Vec::new();

    loop {
        let bfinal = reader.read_bits(1)?;
        let btype = reader.read_bits(2)?;
        match btype {
            0 => {
                reader.align_byte();
                let len_u16 = reader.read_aligned_u16_le()?;
                let nlen = reader.read_aligned_u16_le()?;
                if len_u16 != !nlen {
                    bail!("corrupt DEFLATE stored block length complement");
                }
                let len = usize::from(len_u16);
                if out.len().saturating_add(len) > max_output {
                    bail!("DEFLATE output exceeds maximum allowed size ({max_output} bytes)");
                }
                out.reserve(len);
                for _ in 0..len {
                    out.push(reader.read_aligned_byte()?);
                }
            }
            1 | 2 => {
                let (litlen_table, dist_table) = if btype == 1 {
                    fixed_huffman_tables()?
                } else {
                    read_dynamic_huffman_tables(&mut reader)?
                };
                loop {
                    let sym = litlen_table.decode(&mut reader)?;
                    match sym {
                        0..=255 => {
                            if out.len() >= max_output {
                                bail!(
                                    "DEFLATE output exceeds maximum allowed size ({max_output} bytes)"
                                );
                            }
                            out.push(sym as u8);
                        }
                        256 => break,
                        257..=285 => {
                            let len_idx = usize::from(sym - 257);
                            let length =
                                LEN_BASE[len_idx] + reader.read_bits(LEN_EXTRA[len_idx])? as usize;
                            let dist_sym = usize::from(dist_table.decode(&mut reader)?);
                            if dist_sym >= DIST_BASE.len() {
                                bail!("invalid DEFLATE distance symbol {dist_sym}");
                            }
                            let dist = DIST_BASE[dist_sym]
                                + reader.read_bits(DIST_EXTRA[dist_sym])? as usize;
                            if dist == 0 || dist > out.len() {
                                bail!("invalid DEFLATE backreference distance {dist}");
                            }
                            if out.len().saturating_add(length) > max_output {
                                bail!(
                                    "DEFLATE output exceeds maximum allowed size ({max_output} bytes)"
                                );
                            }
                            out.reserve(length);
                            for _ in 0..length {
                                let b = out[out.len() - dist];
                                out.push(b);
                            }
                        }
                        _ => bail!("invalid DEFLATE literal/length symbol {sym}"),
                    }
                }
            }
            _ => bail!("invalid DEFLATE block type {btype}"),
        }
        if bfinal != 0 {
            break;
        }
    }

    Ok(out)
}

// ---------------------------------------------------------------------------
// Self-contained Trace Viewer HTML (zero innerHTML, safe DOM construction)
// ---------------------------------------------------------------------------

const TRACE_VIEWER_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>PlayRight Trace Viewer</title>
<style>
  :root {
    --bg: #0d1117;
    --panel: #161b22;
    --border: #30363d;
    --text: #e6edf3;
    --muted: #8b949e;
    --accent: #58a6ff;
    --ok: #3fb950;
    --err: #f85149;
    --warn: #d29922;
    --sel: #1f2937;
    --mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
    --sans: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif;
  }
  * { box-sizing: border-box; }
  body { margin: 0; background: var(--bg); color: var(--text); font-family: var(--sans); font-size: 13px; height: 100vh; display: flex; flex-direction: column; overflow: hidden; }
  header { display: flex; align-items: center; justify-content: space-between; padding: 10px 16px; background: var(--panel); border-bottom: 1px solid var(--border); gap: 12px; }
  .title-wrap { display: flex; align-items: center; gap: 10px; min-width: 0; }
  .badge { font-size: 11px; padding: 2px 8px; border-radius: 999px; background: #21262d; border: 1px solid var(--border); color: var(--muted); white-space: nowrap; }
  .badge.err { color: var(--err); border-color: rgba(248,81,73,0.4); }
  .title { font-weight: 600; font-size: 14px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .filmstrip { display: flex; gap: 8px; padding: 8px 16px; background: #0b0f14; border-bottom: 1px solid var(--border); overflow-x: auto; min-height: 76px; align-items: center; }
  .thumb { flex: 0 0 auto; border: 2px solid transparent; border-radius: 4px; overflow: hidden; cursor: pointer; background: var(--panel); }
  .thumb.active { border-color: var(--accent); }
  .thumb img { display: block; height: 54px; width: auto; }
  main { flex: 1; display: grid; grid-template-columns: 340px 1fr; min-height: 0; }
  .actions-pane { border-right: 1px solid var(--border); overflow-y: auto; background: var(--panel); }
  .action-row { display: flex; align-items: center; justify-content: space-between; gap: 8px; padding: 7px 12px; border-bottom: 1px solid rgba(48,54,61,0.5); cursor: pointer; }
  .action-row:hover { background: rgba(88,166,255,0.08); }
  .action-row.selected { background: var(--sel); border-left: 3px solid var(--accent); }
  .action-row.failed .action-name { color: var(--err); }
  .action-name { font-family: var(--mono); font-size: 12px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .action-dur { font-family: var(--mono); font-size: 11px; color: var(--muted); flex-shrink: 0; }
  .right-pane { display: flex; flex-direction: column; min-height: 0; }
  .preview-pane { flex: 1; display: flex; align-items: center; justify-content: center; background: #090c10; overflow: auto; padding: 12px; min-height: 200px; }
  .preview-pane img { max-width: 100%; max-height: 100%; border: 1px solid var(--border); border-radius: 4px; }
  .inspector { height: 260px; border-top: 1px solid var(--border); display: flex; flex-direction: column; background: var(--panel); }
  .tabs { display: flex; border-bottom: 1px solid var(--border); padding: 0 8px; gap: 4px; }
  .tab { background: none; border: none; color: var(--muted); padding: 8px 12px; cursor: pointer; font-size: 12px; border-bottom: 2px solid transparent; }
  .tab.active { color: var(--text); border-bottom-color: var(--accent); }
  .tab-body { flex: 1; overflow: auto; padding: 10px 14px; font-family: var(--mono); font-size: 12px; }
  .kv { margin-bottom: 6px; }
  .kv-key { color: var(--muted); margin-right: 6px; }
  pre { margin: 6px 0; padding: 8px; background: var(--bg); border: 1px solid var(--border); border-radius: 4px; overflow: auto; white-space: pre-wrap; word-break: break-word; }
  .log-row, .net-row { padding: 4px 0; border-bottom: 1px solid rgba(48,54,61,0.4); display: flex; gap: 10px; }
  .lvl-error { color: var(--err); }
  .lvl-warning, .lvl-warn { color: var(--warn); }
  .empty { color: var(--muted); font-style: italic; }
</style>
</head>
<body>
<header>
  <div class="title-wrap">
    <span class="title" id="trace-title">PlayRight Trace Viewer</span>
    <span class="badge" id="trace-browser"></span>
    <span class="badge" id="trace-viewport"></span>
  </div>
  <div class="title-wrap" id="trace-stats"></div>
</header>
<div class="filmstrip" id="filmstrip"></div>
<main>
  <section class="actions-pane" id="actions-list"></section>
  <section class="right-pane">
    <div class="preview-pane" id="preview-pane"></div>
    <div class="inspector">
      <div class="tabs" id="inspector-tabs"></div>
      <div class="tab-body" id="inspector-body"></div>
    </div>
  </section>
</main>
<script>
const TRACE = __PLAYRIGHT_TRACE_JSON__;
(function () {
  const el = (tag, cls, text) => {
    const node = document.createElement(tag);
    if (cls) node.className = cls;
    if (text !== undefined) node.textContent = text;
    return node;
  };
  const clear = (node) => { while (node.firstChild) node.removeChild(node.firstChild); };

  document.getElementById('trace-title').textContent = TRACE.metadata.title || TRACE.fileName;
  document.getElementById('trace-browser').textContent = TRACE.metadata.browserName || 'chromium';
  const vpEl = document.getElementById('trace-viewport');
  if (TRACE.metadata.viewport) {
    vpEl.textContent = TRACE.metadata.viewport.width + 'x' + TRACE.metadata.viewport.height;
  } else {
    vpEl.style.display = 'none';
  }

  const stats = document.getElementById('trace-stats');
  stats.appendChild(el('span', 'badge', TRACE.actions.length + ' actions'));
  stats.appendChild(el('span', 'badge', TRACE.frames.length + ' frames'));
  stats.appendChild(el('span', 'badge', TRACE.network.length + ' requests'));
  stats.appendChild(el('span', 'badge', TRACE.console.length + ' console'));
  if (TRACE.errors.length > 0) {
    stats.appendChild(el('span', 'badge err', TRACE.errors.length + ' errors'));
  }

  let selectedActionIdx = TRACE.actions.length > 0 ? 0 : -1;
  let selectedFrameIdx = TRACE.frames.length > 0 ? 0 : -1;
  let activeTab = 'call';

  function renderFilmstrip() {
    const strip = document.getElementById('filmstrip');
    clear(strip);
    if (TRACE.frames.length === 0) {
      strip.appendChild(el('span', 'empty', 'No screenshots captured in this trace.'));
      return;
    }
    TRACE.frames.forEach((f, idx) => {
      const btn = el('div', 'thumb' + (idx === selectedFrameIdx ? ' active' : ''));
      const img = document.createElement('img');
      img.src = f.resourceUrl;
      img.alt = 'Frame ' + (idx + 1);
      btn.appendChild(img);
      btn.addEventListener('click', () => {
        selectedFrameIdx = idx;
        renderFilmstrip();
        renderPreview();
      });
      strip.appendChild(btn);
    });
  }

  function nearestFrameForTime(ts) {
    if (TRACE.frames.length === 0) return -1;
    let best = 0;
    let bestDiff = Math.abs(TRACE.frames[0].timestamp - ts);
    for (let i = 1; i < TRACE.frames.length; i++) {
      const diff = Math.abs(TRACE.frames[i].timestamp - ts);
      if (diff < bestDiff) {
        best = i;
        bestDiff = diff;
      }
    }
    return best;
  }

  function renderActions() {
    const list = document.getElementById('actions-list');
    clear(list);
    if (TRACE.actions.length === 0) {
      list.appendChild(el('div', 'action-row empty', 'No actions recorded.'));
      return;
    }
    TRACE.actions.forEach((act, idx) => {
      const cls = 'action-row' + (idx === selectedActionIdx ? ' selected' : '') + (act.error ? ' failed' : '');
      const row = el('div', cls);
      if (act.parentId) row.style.paddingLeft = '26px';
      const label = act.title ? act.title : act.apiName + (act.params && act.params.selector ? ' ' + act.params.selector : act.params && act.params.url ? ' ' + act.params.url : '');
      row.appendChild(el('span', 'action-name', label));
      row.appendChild(el('span', 'action-dur', Math.round(act.durationMs) + 'ms'));
      row.addEventListener('click', () => {
        selectedActionIdx = idx;
        if (TRACE.frames.length > 0) {
          selectedFrameIdx = nearestFrameForTime(act.endTime || act.startTime);
        }
        renderActions();
        renderFilmstrip();
        renderPreview();
        renderInspector();
      });
      list.appendChild(row);
    });
  }

  function renderPreview() {
    const pane = document.getElementById('preview-pane');
    clear(pane);
    if (selectedFrameIdx >= 0 && TRACE.frames[selectedFrameIdx]) {
      const img = document.createElement('img');
      img.src = TRACE.frames[selectedFrameIdx].resourceUrl;
      img.alt = 'Trace screenshot';
      pane.appendChild(img);
    } else {
      pane.appendChild(el('span', 'empty', 'No preview frame available.'));
    }
  }

  const TABS = [
    { id: 'call', label: 'Call' },
    { id: 'console', label: 'Console (' + TRACE.console.length + ')' },
    { id: 'network', label: 'Network (' + TRACE.network.length + ')' },
    { id: 'snapshots', label: 'Snapshots (' + TRACE.snapshots.length + ')' },
    { id: 'errors', label: 'Errors (' + TRACE.errors.length + ')' },
  ];

  function renderTabs() {
    const bar = document.getElementById('inspector-tabs');
    clear(bar);
    TABS.forEach((t) => {
      const btn = el('button', 'tab' + (t.id === activeTab ? ' active' : ''), t.label);
      btn.addEventListener('click', () => {
        activeTab = t.id;
        renderTabs();
        renderInspector();
      });
      bar.appendChild(btn);
    });
  }

  function renderInspector() {
    const body = document.getElementById('inspector-body');
    clear(body);
    if (activeTab === 'call') {
      const act = TRACE.actions[selectedActionIdx];
      if (!act) {
        body.appendChild(el('div', 'empty', 'Select an action to inspect.'));
        return;
      }
      const addKv = (k, v) => {
        const d = el('div', 'kv');
        d.appendChild(el('span', 'kv-key', k + ':'));
        d.appendChild(el('span', '', v));
        body.appendChild(d);
      };
      addKv('API', act.apiName);
      addKv('Duration', Math.round(act.durationMs) + 'ms');
      if (act.params && Object.keys(act.params).length > 0) {
        body.appendChild(el('div', 'kv-key', 'Parameters:'));
        body.appendChild(el('pre', '', JSON.stringify(act.params, null, 2)));
      }
      if (act.error) {
        body.appendChild(el('div', 'lvl-error', act.error.name + ': ' + act.error.message));
        if (act.error.stack) body.appendChild(el('pre', 'lvl-error', act.error.stack));
      }
      if (act.stack && act.stack.length > 0) {
        body.appendChild(el('div', 'kv-key', 'Call stack:'));
        const txt = act.stack.map((f) => (f.function ? f.function + ' ' : '') + f.file + ':' + f.line + ':' + f.column).join('\n');
        body.appendChild(el('pre', '', txt));
      }
    } else if (activeTab === 'console') {
      if (TRACE.console.length === 0) {
        body.appendChild(el('div', 'empty', 'No console messages recorded.'));
        return;
      }
      TRACE.console.forEach((c) => {
        const row = el('div', 'log-row lvl-' + c.messageType);
        row.appendChild(el('span', '', '[' + c.messageType + ']'));
        row.appendChild(el('span', '', c.text));
        body.appendChild(row);
      });
    } else if (activeTab === 'network') {
      if (TRACE.network.length === 0) {
        body.appendChild(el('div', 'empty', 'No network requests recorded.'));
        return;
      }
      TRACE.network.forEach((n) => {
        const row = el('div', 'net-row' + (n.status >= 400 || n.status < 0 ? ' lvl-error' : ''));
        row.appendChild(el('span', '', n.method));
        row.appendChild(el('span', '', n.failureText ? 'FAIL' : String(n.status)));
        row.appendChild(el('span', '', n.url));
        if (n.mimeType) row.appendChild(el('span', 'kv-key', n.mimeType));
        body.appendChild(row);
      });
    } else if (activeTab === 'snapshots') {
      if (TRACE.snapshots.length === 0) {
        body.appendChild(el('div', 'empty', 'No DOM snapshots recorded.'));
        return;
      }
      TRACE.snapshots.forEach((s) => {
        const row = el('div', 'log-row');
        row.appendChild(el('span', '', s.snapshotName));
        row.appendChild(el('span', 'kv-key', s.frameUrl));
        body.appendChild(row);
      });
    } else if (activeTab === 'errors') {
      if (TRACE.errors.length === 0) {
        body.appendChild(el('div', 'empty', 'No errors recorded.'));
        return;
      }
      TRACE.errors.forEach((e) => {
        body.appendChild(el('div', 'lvl-error', e.name + ': ' + e.message));
        if (e.stack) body.appendChild(el('pre', 'lvl-error', e.stack));
      });
    }
  }

  renderFilmstrip();
  renderActions();
  renderPreview();
  renderTabs();
  renderInspector();
})();
</script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::*;

    fn build_store_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut local = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let offset = local.len() as u32;
            let name_bytes = name.as_bytes();
            let crc = crc32_ieee(data);
            let len = data.len() as u32;
            let name_len = name_bytes.len() as u16;

            local.extend_from_slice(&ZIP_LOCAL_HEADER_SIG.to_le_bytes());
            local.extend_from_slice(&20u16.to_le_bytes());
            local.extend_from_slice(&0x0800u16.to_le_bytes());
            local.extend_from_slice(&ZIP_METHOD_STORE.to_le_bytes());
            local.extend_from_slice(&0u16.to_le_bytes());
            local.extend_from_slice(&0u16.to_le_bytes());
            local.extend_from_slice(&crc.to_le_bytes());
            local.extend_from_slice(&len.to_le_bytes());
            local.extend_from_slice(&len.to_le_bytes());
            local.extend_from_slice(&name_len.to_le_bytes());
            local.extend_from_slice(&0u16.to_le_bytes());
            local.extend_from_slice(name_bytes);
            local.extend_from_slice(data);

            central.extend_from_slice(&ZIP_CENTRAL_HEADER_SIG.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0x0800u16.to_le_bytes());
            central.extend_from_slice(&ZIP_METHOD_STORE.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&len.to_le_bytes());
            central.extend_from_slice(&len.to_le_bytes());
            central.extend_from_slice(&name_len.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }
        let cd_offset = local.len() as u32;
        let cd_size = central.len() as u32;
        let count = entries.len() as u16;
        let mut out = local;
        out.extend_from_slice(&central);
        out.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn zip_slip_guard_rejects_traversal_and_absolute() {
        assert!(validate_zip_entry_name("../etc/passwd").is_err());
        assert!(validate_zip_entry_name("resources/../../secret").is_err());
        assert!(validate_zip_entry_name("/abs/path").is_err());
        assert!(validate_zip_entry_name("C:\\windows\\win.ini").is_err());
        assert!(validate_zip_entry_name("bad\0name").is_err());
        assert_eq!(
            validate_zip_entry_name("resources/abc123.jpeg").unwrap(),
            "resources/abc123.jpeg"
        );
    }

    #[test]
    fn inflate_raw_decodes_stored_and_fixed_huffman_blocks() {
        // Stored block: BFINAL=1, BTYPE=00 (byte 0x01), LEN=5, NLEN=!5, "hello"
        let stored = [0x01, 0x05, 0x00, 0xFA, 0xFF, b'h', b'e', b'l', b'l', b'o'];
        assert_eq!(inflate_raw(&stored, 1024).unwrap(), b"hello");

        // Fixed Huffman encoding of "hello" (pre-verified RFC 1951 bytes: 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00)
        let fixed = [0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00];
        assert_eq!(inflate_raw(&fixed, 1024).unwrap(), b"hello");

        // Decompression bomb guard rejects output exceeding max_output.
        assert!(inflate_raw(&fixed, 3).is_err());
    }

    #[test]
    fn loaded_trace_parses_ndjson_and_sanitizes_html() {
        let trace_ndjson = concat!(
            "{\"type\":\"context-options\",\"version\":7,\"origin\":\"library\",\"browserName\":\"chromium\",\"title\":\"My </script> Trace\",\"wallTime\":1700000000000,\"monotonicTime\":10.0,\"options\":{\"viewport\":{\"width\":1280,\"height\":720}}}\n",
            "{\"type\":\"before\",\"callId\":\"call@1\",\"startTime\":12.0,\"class\":\"Page\",\"method\":\"goto\",\"apiName\":\"page.goto\",\"params\":{\"url\":\"http://localhost/home\"}}\n",
            "{\"type\":\"after\",\"callId\":\"call@1\",\"endTime\":45.5}\n",
            "{\"type\":\"console\",\"time\":20.0,\"messageType\":\"log\",\"text\":\"hello console\",\"location\":{\"url\":\"http://localhost/home\",\"lineNumber\":1,\"columnNumber\":0}}\n",
            "{\"type\":\"screencast-frame\",\"pageId\":\"page@1\",\"sha1\":\"deadbeef.jpeg\",\"width\":1280,\"height\":720,\"timestamp\":46.0}\n"
        );
        let network_ndjson = "{\"type\":\"resource-snapshot\",\"snapshot\":{\"request\":{\"method\":\"GET\",\"url\":\"http://localhost/home\"},\"response\":{\"status\":200,\"statusText\":\"OK\",\"content\":{\"size\":128,\"mimeType\":\"text/html\"}},\"time\":10,\"_monotonicTime\":15.0}}\n";
        let zip = build_store_zip(&[
            ("trace.trace", trace_ndjson.as_bytes()),
            ("trace.network", network_ndjson.as_bytes()),
            ("resources/deadbeef.jpeg", b"\xFF\xD8\xFF\xE0fakejpeg"),
        ]);

        let loaded = LoadedTrace::from_zip_bytes(&zip, "trace.zip").unwrap();
        assert_eq!(loaded.payload.metadata.version, 7);
        assert_eq!(loaded.payload.actions.len(), 1);
        assert_eq!(loaded.payload.actions[0].api_name, "page.goto");
        assert_eq!(loaded.payload.console.len(), 1);
        assert_eq!(loaded.payload.frames.len(), 1);
        assert_eq!(loaded.payload.network.len(), 1);
        assert!(loaded.resources.contains_key("resources/deadbeef.jpeg"));
        // Embedded JSON must escape `</script>` and template must not use innerHTML.
        assert!(!loaded.viewer_html.contains("My </script> Trace"));
        assert!(!loaded.viewer_html.contains("innerHTML"));
    }

    #[test]
    fn resource_subpath_validation_blocks_traversal() {
        assert_eq!(
            validate_resource_subpath("abc.jpeg").as_deref(),
            Some("resources/abc.jpeg")
        );
        assert!(validate_resource_subpath("../trace.trace").is_none());
        assert!(validate_resource_subpath("a/../b").is_none());
        assert!(validate_resource_subpath("").is_none());
        assert!(validate_resource_subpath("/abs").is_none());
    }
}
