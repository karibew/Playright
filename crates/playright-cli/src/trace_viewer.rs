//! Self-contained Playwright-compatible Trace Viewer (`playright show-trace <trace.zip>`) (#65).
//!
//! Reads a `trace.zip` archive (supporting both STORE and raw DEFLATE via a pure-Rust RFC 1951
//! inflater with zip-slip and decompression-bomb guards), parses `trace.trace` and `trace.network`
//! NDJSON streams, and serves a self-contained local HTML Trace Viewer on loopback (`127.0.0.1`).

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::html_reporter::escape_json_for_script;

pub(crate) const DEFAULT_SHOW_TRACE_HOST: &str = "127.0.0.1";
pub(crate) const DEFAULT_SHOW_TRACE_PORT: u16 = 9324;

const TRACE_CONN_LIMIT: usize = 64;
const MAX_REQUEST_HEADER_BYTES: usize = 32 * 1024;
const TRACE_DATA_PLACEHOLDER: &str = "__PLAYRIGHT_TRACE_JSON__";
const TRACE_VIEWER_CSP: &str = "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'";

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

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TraceBoundingBox {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) width: f64,
    pub(crate) height: f64,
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
    pub(crate) locator: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) selector: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) page_url: Option<String>,
    #[serde(rename = "box", skip_serializing_if = "Option::is_none")]
    pub(crate) box_rect: Option<TraceBoundingBox>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dom_snippet: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) aria_snapshot: Option<String>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) call_id: Option<String>,
    #[serde(rename = "box", skip_serializing_if = "Option::is_none")]
    pub(crate) box_rect: Option<TraceBoundingBox>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TraceSnapshotEntry {
    pub(crate) call_id: String,
    pub(crate) snapshot_name: String,
    pub(crate) page_id: String,
    pub(crate) frame_url: String,
    pub(crate) timestamp: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dom_snippet: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) aria_snapshot: Option<String>,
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

        let payload = parse_trace_streams(file_name, trace_bytes, network_data.unwrap_or(&[]))?;

        let mut resources = BTreeMap::new();
        for (name, data) in entries {
            if name.starts_with("resources/") {
                resources.insert(name, data);
            }
        }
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
                let locator = ev
                    .get("locator")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let selector = ev
                    .get("selector")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let page_url = ev
                    .get("pageUrl")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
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
                    locator,
                    selector,
                    page_url,
                    box_rect: None,
                    dom_snippet: None,
                    aria_snapshot: None,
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
                    if let Some(b) = ev.get("box").and_then(extract_bounding_box) {
                        actions[idx].box_rect = Some(b);
                    }
                    if let Some(s) = ev
                        .get("domSnippet")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        actions[idx].dom_snippet = Some(s.to_string());
                    }
                    if let Some(s) = ev
                        .get("ariaSnapshot")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        actions[idx].aria_snapshot = Some(s.to_string());
                    }
                    if let Some(u) = ev
                        .get("pageUrl")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        actions[idx].page_url = Some(u.to_string());
                    }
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
            "event" if ev.get("method").and_then(Value::as_str) == Some("pageError") => {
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
                        call_id: ev
                            .get("callId")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string),
                        box_rect: ev.get("box").and_then(extract_bounding_box),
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
                        dom_snippet: snap
                            .get("domSnippet")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string),
                        aria_snapshot: snap
                            .get("ariaSnapshot")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string),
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

fn extract_bounding_box(val: &Value) -> Option<TraceBoundingBox> {
    let x = val.get("x").and_then(Value::as_f64)?;
    let y = val.get("y").and_then(Value::as_f64)?;
    let width = val.get("width").and_then(Value::as_f64)?;
    let height = val.get("height").and_then(Value::as_f64)?;
    if !x.is_finite()
        || !y.is_finite()
        || !width.is_finite()
        || !height.is_finite()
        || width < 0.0
        || height < 0.0
    {
        return None;
    }
    Some(TraceBoundingBox {
        x,
        y,
        width,
        height,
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
// Strict defense-in-depth secret redaction & AI Prompt bundle generator
// ---------------------------------------------------------------------------

const SENSITIVE_FIELD_NAMES: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-api-key",
    "x-auth-token",
    "x-access-token",
    "x-csrf-token",
    "x-xsrf-token",
    "api-key",
    "api_key",
    "apikey",
    "access-token",
    "access_token",
    "accesstoken",
    "refresh-token",
    "refresh_token",
    "refreshtoken",
    "auth-token",
    "auth_token",
    "authtoken",
    "session-token",
    "session_token",
    "sessiontoken",
    "id-token",
    "id_token",
    "idtoken",
    "client-secret",
    "client_secret",
    "clientsecret",
    "private-key",
    "private_key",
    "privatekey",
    "secret-key",
    "secret_key",
    "secretkey",
    "secret",
    "token",
    "password",
    "passwd",
    "pwd",
    "passphrase",
    "credential",
    "credentials",
];

const VENDOR_SECRET_PREFIXES: &[&str] = &[
    "sk_live_",
    "sk_test_",
    "rk_live_",
    "rk_test_",
    "whsec_",
    "github_pat_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxr-",
    "xoxs-",
    "sk-proj-",
    "sk-ant-",
];

fn is_sensitive_field_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    SENSITIVE_FIELD_NAMES.contains(&lower.as_str())
        || lower.ends_with("_secret")
        || lower.ends_with("-secret")
        || lower.ends_with("_token")
        || lower.ends_with("-token")
        || lower.ends_with("_password")
        || lower.ends_with("-password")
        || lower.ends_with("_key")
        || lower.ends_with("-key")
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
}

fn is_b64url_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

fn redact_pem_blocks(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("-----BEGIN ") {
        let after_begin = &rest[start..];
        let Some(hdr_end) = after_begin.find("-----") else {
            break;
        };
        let after_first = &after_begin[hdr_end + 5..];
        let Some(line_end) = after_first.find("-----") else {
            break;
        };
        let label = &after_first[..line_end];
        if !label.to_ascii_uppercase().contains("PRIVATE KEY") {
            out.push_str(&rest[..start + 11]);
            rest = &rest[start + 11..];
            continue;
        }
        out.push_str(&rest[..start]);
        out.push_str("[REDACTED_PRIVATE_KEY]");
        if let Some(end_marker) = after_begin.find("-----END ") {
            let tail = &after_begin[end_marker + 9..];
            if let Some(close_dashes) = tail.find("-----") {
                rest = &tail[close_dashes + 5..];
                continue;
            }
        }
        return out;
    }
    out.push_str(rest);
    out
}

fn redact_jwts(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"eyJ")
            && (i == 0 || !is_b64url_byte(bytes[i - 1]))
        {
            let mut j = i;
            while j < bytes.len() && is_b64url_byte(bytes[j]) {
                j += 1;
            }
            if j - i >= 8 && j < bytes.len() && bytes[j] == b'.' {
                let p2_start = j + 1;
                if bytes[p2_start..].starts_with(b"eyJ") {
                    let mut k = p2_start;
                    while k < bytes.len() && is_b64url_byte(bytes[k]) {
                        k += 1;
                    }
                    if k - p2_start >= 8 && k < bytes.len() && bytes[k] == b'.' {
                        let p3_start = k + 1;
                        let mut m = p3_start;
                        while m < bytes.len() && is_b64url_byte(bytes[m]) {
                            m += 1;
                        }
                        if m - p3_start >= 8 {
                            out.push_str("[REDACTED_JWT]");
                            i = m;
                            continue;
                        }
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_auth_schemes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let matched_scheme = if i == 0 || !bytes[i - 1].is_ascii_alphanumeric() {
            if bytes[i..].len() >= 7
                && bytes[i..i + 6].eq_ignore_ascii_case(b"bearer")
                && bytes[i + 6].is_ascii_whitespace()
            {
                Some(6usize)
            } else if bytes[i..].len() >= 6
                && bytes[i..i + 5].eq_ignore_ascii_case(b"basic")
                && bytes[i + 5].is_ascii_whitespace()
            {
                Some(5usize)
            } else {
                None
            }
        } else {
            None
        };

        if let Some(slen) = matched_scheme {
            let mut j = i + slen;
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                j += 1;
            }
            let tok_start = j;
            while j < bytes.len() && is_token_byte(bytes[j]) {
                j += 1;
            }
            if j - tok_start >= 4 {
                out.push_str(&input[i..tok_start]);
                out.push_str("[REDACTED]");
                i = j;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_vendor_keys(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let boundary_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if boundary_ok {
            let mut matched = false;
            for &prefix in VENDOR_SECRET_PREFIXES {
                if bytes[i..].starts_with(prefix.as_bytes()) {
                    let mut j = i + prefix.len();
                    while j < bytes.len()
                        && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'_' | b'-'))
                    {
                        j += 1;
                    }
                    if j - (i + prefix.len()) >= 6 {
                        out.push_str("[REDACTED_KEY]");
                        i = j;
                        matched = true;
                        break;
                    }
                }
            }
            if matched {
                continue;
            }
            // Google API keys: AIza + >=20 base64url chars
            if bytes[i..].starts_with(b"AIza") {
                let mut j = i + 4;
                while j < bytes.len() && is_b64url_byte(bytes[j]) {
                    j += 1;
                }
                if j - i >= 24 {
                    out.push_str("[REDACTED_KEY]");
                    i = j;
                    continue;
                }
            }
            // AWS Access Key IDs: AKIA/ASIA + 16 uppercase alphanumeric chars
            if (bytes[i..].starts_with(b"AKIA") || bytes[i..].starts_with(b"ASIA"))
                && i + 20 <= bytes.len()
                && bytes[i + 4..i + 20]
                    .iter()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                && (i + 20 == bytes.len() || !bytes[i + 20].is_ascii_alphanumeric())
            {
                out.push_str("[REDACTED_KEY]");
                i += 20;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_sensitive_headers_and_pairs(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for (line_idx, line) in input.split('\n').enumerate() {
        if line_idx > 0 {
            out.push('\n');
        }
        out.push_str(&redact_line_headers_and_pairs(line));
    }
    out
}

fn redact_line_headers_and_pairs(line: &str) -> String {
    // 1. Whole-line HTTP header style: `Authorization: ...`, `Cookie: ...`, `Set-Cookie: ...`, `X-API-Key: ...`
    let trimmed = line.trim_start();
    if let Some((raw_key, _rest)) = trimmed.split_once(':') {
        let key_clean = raw_key.trim().trim_matches(|c| c == '"' || c == '\'');
        if !key_clean.is_empty()
            && key_clean
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            && is_sensitive_field_name(key_clean)
            && !trimmed.starts_with('{')
        {
            let indent_len = line.len() - trimmed.len();
            let mut rewritten = String::with_capacity(line.len());
            rewritten.push_str(&line[..indent_len]);
            rewritten.push_str(raw_key);
            rewritten.push_str(": [REDACTED]");
            return rewritten;
        }
    }

    // 2. JSON `"key": "value"` and inline `key=value` pairs inside a line.
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < bytes.len() {
        // JSON quoted key: `"password": "secret"`
        if bytes[i] == b'"' {
            if let Some(close_q) = line[i + 1..].find('"') {
                let key = &line[i + 1..i + 1 + close_q];
                let after_key_idx = i + 1 + close_q + 1;
                if is_sensitive_field_name(key) && after_key_idx < bytes.len() {
                    let mut j = after_key_idx;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b':' {
                        j += 1;
                        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                            j += 1;
                        }
                        if j < bytes.len() && bytes[j] == b'"' {
                            let mut k = j + 1;
                            let mut escaped = false;
                            while k < bytes.len() {
                                if escaped {
                                    escaped = false;
                                } else if bytes[k] == b'\\' {
                                    escaped = true;
                                } else if bytes[k] == b'"' {
                                    break;
                                }
                                k += 1;
                            }
                            if k < bytes.len() && bytes[k] == b'"' {
                                out.push_str(&line[i..j + 1]);
                                out.push_str("[REDACTED]\"");
                                i = k + 1;
                                continue;
                            }
                        }
                    }
                }
            }
        }

        // Inline `key=value` or `key: value` for sensitive keys
        let boundary_ok =
            i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'_' | b'-'));
        if boundary_ok && bytes[i].is_ascii_alphabetic() {
            let mut k_end = i;
            while k_end < bytes.len()
                && (bytes[k_end].is_ascii_alphanumeric() || matches!(bytes[k_end], b'_' | b'-'))
            {
                k_end += 1;
            }
            let key = &line[i..k_end];
            if is_sensitive_field_name(key) && k_end < bytes.len() {
                if bytes[k_end] == b'=' {
                    let mut v_start = k_end + 1;
                    let quote = if v_start < bytes.len()
                        && matches!(bytes[v_start], b'"' | b'\'')
                    {
                        let q = bytes[v_start];
                        v_start += 1;
                        Some(q)
                    } else {
                        None
                    };
                    let mut v_end = v_start;
                    while v_end < bytes.len() {
                        if let Some(q) = quote {
                            if bytes[v_end] == q {
                                break;
                            }
                        } else if bytes[v_end].is_ascii_whitespace()
                            || matches!(bytes[v_end], b';' | b',' | b'&' | b'"' | b'\'' | b')' | b'>' | b']' | b'}')
                        {
                            break;
                        }
                        v_end += 1;
                    }
                    if v_end > v_start {
                        out.push_str(&line[i..v_start]);
                        out.push_str("[REDACTED]");
                        if let Some(q) = quote {
                            if v_end < bytes.len() && bytes[v_end] == q {
                                out.push(q as char);
                                i = v_end + 1;
                                continue;
                            }
                        }
                        i = v_end;
                        continue;
                    }
                } else if bytes[k_end] == b':'
                    && k_end + 1 < bytes.len()
                    && bytes[k_end + 1] == b' '
                {
                    let v_start = k_end + 2;
                    let mut v_end = v_start;
                    while v_end < bytes.len()
                        && !matches!(bytes[v_end], b';' | b',' | b'\r' | b'\n')
                    {
                        v_end += 1;
                    }
                    if v_end > v_start {
                        out.push_str(&line[i..v_start]);
                        out.push_str("[REDACTED]");
                        i = v_end;
                        continue;
                    }
                }
            }
        }

        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_html_password_values(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    if !lower.contains("<input") || !lower.contains("password") {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(rel_start) = rest.to_ascii_lowercase().find("<input") {
        out.push_str(&rest[..rel_start]);
        let tag_slice = &rest[rel_start..];
        let Some(tag_end) = tag_slice.find('>') else {
            out.push_str(tag_slice);
            return out;
        };
        let tag = &tag_slice[..=tag_end];
        let tag_lower = tag.to_ascii_lowercase();
        let is_pw = tag_lower.contains("type=\"password\"")
            || tag_lower.contains("type='password'")
            || tag_lower.contains("type=password");
        if is_pw {
            out.push_str(&redact_attr_value_in_tag(tag, "value"));
        } else {
            out.push_str(tag);
        }
        rest = &tag_slice[tag_end + 1..];
    }
    out.push_str(rest);
    out
}

fn redact_attr_value_in_tag(tag: &str, attr_name: &str) -> String {
    let bytes = tag.as_bytes();
    let needle = attr_name.as_bytes();
    let mut out = String::with_capacity(tag.len());
    let mut i = 0;
    while i < bytes.len() {
        let boundary_ok = i > 0 && bytes[i - 1].is_ascii_whitespace();
        if boundary_ok
            && i + needle.len() < bytes.len()
            && bytes[i..i + needle.len()].eq_ignore_ascii_case(needle)
            && bytes[i + needle.len()] == b'='
        {
            let mut v_start = i + needle.len() + 1;
            let quote = if v_start < bytes.len() && matches!(bytes[v_start], b'"' | b'\'') {
                let q = bytes[v_start];
                v_start += 1;
                Some(q)
            } else {
                None
            };
            let mut v_end = v_start;
            while v_end < bytes.len() {
                if let Some(q) = quote {
                    if bytes[v_end] == q {
                        break;
                    }
                } else if bytes[v_end].is_ascii_whitespace() || bytes[v_end] == b'>' {
                    break;
                }
                v_end += 1;
            }
            out.push_str(&tag[i..v_start]);
            out.push_str("[REDACTED]");
            if let Some(q) = quote {
                if v_end < bytes.len() && bytes[v_end] == q {
                    out.push(q as char);
                    i = v_end + 1;
                    continue;
                }
            }
            i = v_end;
            continue;
        }
        let ch = tag[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Defense-in-depth secret redactor for AI Debug Prompts (`playright show-trace` and `playright watch`).
/// Redacts URL credentials/tokens, HTTP auth/cookie/API-key headers, JWTs, Bearer/Basic tokens,
/// vendor API keys (Stripe, GitHub, Google, Slack, AWS, OpenAI/Anthropic), PEM private keys,
/// HTML password input values, and password/secret key-value pairs.
pub(crate) fn redact_ai_prompt_secrets(text: &str) -> String {
    let s0 = redact_html_password_values(text);
    let s1 = redact_pem_blocks(&s0);
    let s2 = crate::format::redact_url_secrets(&s1);
    let s3 = redact_jwts(&s2);
    let s4 = redact_auth_schemes(&s3);
    let s5 = redact_vendor_keys(&s4);
    redact_sensitive_headers_and_pairs(&s5)
}

fn is_password_target(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.contains("password") || lower.contains("passwd") || lower.contains("passphrase")
}

fn redact_json_value(val: &Value, parent_is_password: bool) -> Value {
    match val {
        Value::String(s) => {
            if parent_is_password {
                Value::String("[REDACTED]".to_string())
            } else {
                Value::String(redact_ai_prompt_secrets(s))
            }
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|item| redact_json_value(item, parent_is_password))
                .collect(),
        ),
        Value::Object(map) => {
            let selector_is_pw = map
                .get("selector")
                .and_then(Value::as_str)
                .is_some_and(is_password_target)
                || map
                    .get("locator")
                    .and_then(Value::as_str)
                    .is_some_and(is_password_target);
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                let sensitive = is_sensitive_field_name(k)
                    || (selector_is_pw && matches!(k.as_str(), "value" | "text"));
                if sensitive {
                    out.insert(k.clone(), Value::String("[REDACTED]".to_string()));
                } else {
                    out.insert(k.clone(), redact_json_value(v, false));
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

fn resolve_prompt_selection(
    payload: &TraceViewerPayload,
    action_idx: Option<usize>,
    frame_idx: Option<usize>,
) -> (Option<usize>, Option<usize>) {
    let resolved_action = action_idx
        .filter(|&i| i < payload.actions.len())
        .or_else(|| {
            let fi = frame_idx.filter(|&f| f < payload.frames.len())?;
            let frame = &payload.frames[fi];
            if let Some(ref cid) = frame.call_id {
                if let Some(idx) = payload.actions.iter().position(|a| &a.call_id == cid) {
                    return Some(idx);
                }
            }
            payload
                .actions
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| {
                    let da = ((a.end_time.max(a.start_time)) - frame.timestamp).abs();
                    let db = ((b.end_time.max(b.start_time)) - frame.timestamp).abs();
                    da.total_cmp(&db)
                })
                .map(|(i, _)| i)
        })
        .or_else(|| {
            payload
                .actions
                .iter()
                .position(|a| a.error.is_some())
                .or_else(|| payload.actions.len().checked_sub(1))
        });

    let resolved_frame = frame_idx
        .filter(|&f| f < payload.frames.len())
        .or_else(|| {
            let ai = resolved_action?;
            let act = &payload.actions[ai];
            if !act.call_id.is_empty() {
                if let Some(fi) = payload
                    .frames
                    .iter()
                    .position(|f| f.call_id.as_deref() == Some(act.call_id.as_str()))
                {
                    return Some(fi);
                }
            }
            let target_ts = if act.end_time > 0.0 {
                act.end_time
            } else {
                act.start_time
            };
            payload
                .frames
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| {
                    (a.timestamp - target_ts)
                        .abs()
                        .total_cmp(&(b.timestamp - target_ts).abs())
                })
                .map(|(i, _)| i)
        })
        .or_else(|| payload.frames.len().checked_sub(1));

    (resolved_action, resolved_frame)
}

/// Builds a concise, strictly secret-redacted Markdown prompt for AI coding assistants
/// capturing the selected action/frame, error, locator/DOM/ARIA context, and nearby console/network logs.
pub(crate) fn build_ai_prompt_markdown(
    payload: &TraceViewerPayload,
    action_idx: Option<usize>,
    frame_idx: Option<usize>,
) -> (String, Option<usize>, Option<usize>) {
    let (sel_action_idx, sel_frame_idx) = resolve_prompt_selection(payload, action_idx, frame_idx);
    let sel_action = sel_action_idx.map(|i| &payload.actions[i]);
    let sel_frame = sel_frame_idx.map(|i| &payload.frames[i]);

    let mut md = String::with_capacity(2048);
    let _ = writeln!(md, "# PlayRight Debug Context\n");
    let _ = writeln!(
        md,
        "- **Trace:** {} (`{}`)",
        payload.metadata.title, payload.file_name
    );
    let vp_str = payload
        .metadata
        .viewport
        .as_ref()
        .map(|v| format!("{}x{}", v.width, v.height))
        .unwrap_or_else(|| "unknown".to_string());
    let _ = writeln!(
        md,
        "- **Browser:** {} | **Viewport:** {}",
        payload.metadata.browser_name, vp_str
    );

    if let Some(act) = sel_action {
        let idx = sel_action_idx.unwrap_or(0);
        let status = if act.error.is_some() { "FAILED" } else { "OK" };
        let _ = writeln!(md, "\n## Selected Step (#{} — {})", idx + 1, status);
        let _ = writeln!(md, "- **API:** `{}` ({:.0}ms)", act.api_name, act.duration_ms);
        if let Some(ref title) = act.title {
            let _ = writeln!(md, "- **Title:** {}", title);
        }
        if let Some(ref loc) = act.locator {
            let _ = writeln!(md, "- **Locator:** `{}`", loc);
        }
        if let Some(ref sel) = act.selector {
            let _ = writeln!(md, "- **Selector:** `{}`", sel);
        }
        if let Some(ref url) = act.page_url {
            let _ = writeln!(md, "- **Page URL:** `{}`", url);
        }
        if let Some(ref b) = act.box_rect {
            let _ = writeln!(
                md,
                "- **Target Box:** x={:.0}, y={:.0}, w={:.0}, h={:.0}",
                b.x, b.y, b.width, b.height
            );
        }
        if let Some(obj) = act.params.as_object() {
            if !obj.is_empty() {
                let pw_action = act.locator.as_deref().is_some_and(is_password_target)
                    || act.selector.as_deref().is_some_and(is_password_target);
                let redacted_params = redact_json_value(&act.params, pw_action);
                if let Ok(pretty) = serde_json::to_string_pretty(&redacted_params) {
                    let _ = writeln!(md, "\n### Parameters\n```json\n{}\n```", truncate_chars(&pretty, 800));
                }
            }
        }
        if !act.stack.is_empty() {
            let _ = writeln!(md, "\n### Call Stack");
            for f in act.stack.iter().take(6) {
                let func = f.function.as_deref().unwrap_or("<anonymous>");
                let _ = writeln!(md, "- `{}` at `{}:{}:{}`", func, f.file, f.line, f.column);
            }
        }
    }

    let primary_err = sel_action
        .and_then(|a| a.error.as_ref())
        .or_else(|| payload.errors.first());
    if let Some(err) = primary_err {
        let _ = writeln!(md, "\n## Error");
        let _ = writeln!(md, "**{}:** {}", err.name, err.message);
        if let Some(ref stack) = err.stack {
            let _ = writeln!(md, "```\n{}\n```", truncate_chars(stack, 1200));
        }
    }

    if let Some(frame) = sel_frame {
        let fi = sel_frame_idx.unwrap_or(0);
        let _ = writeln!(md, "\n## Screenshot Frame");
        let _ = writeln!(
            md,
            "- **Frame:** #{} of {} (`{}`) — {}x{} @ {:.1}ms",
            fi + 1,
            payload.frames.len(),
            frame.resource_url,
            frame.width,
            frame.height,
            frame.timestamp
        );
    }

    // DOM / ARIA snapshot from selected action or matching/nearest frame snapshot
    let matched_snap = sel_action.and_then(|act| {
        if !act.call_id.is_empty() {
            payload
                .snapshots
                .iter()
                .find(|s| s.call_id == act.call_id)
        } else {
            None
        }
    });
    let dom_snippet = sel_action
        .and_then(|a| a.dom_snippet.as_deref())
        .or_else(|| matched_snap.and_then(|s| s.dom_snippet.as_deref()));
    let aria_snapshot = sel_action
        .and_then(|a| a.aria_snapshot.as_deref())
        .or_else(|| matched_snap.and_then(|s| s.aria_snapshot.as_deref()));

    if dom_snippet.is_some() || aria_snapshot.is_some() {
        let _ = writeln!(md, "\n## DOM / ARIA Context");
        if let Some(dom) = dom_snippet {
            let _ = writeln!(md, "```html\n{}\n```", truncate_chars(dom, 1024));
        }
        if let Some(aria) = aria_snapshot {
            let _ = writeln!(md, "```yaml\n{}\n```", truncate_chars(aria, 1500));
        }
    }

    // Nearby console logs (within +-5000ms of anchor time, fallback to last 10)
    let anchor_ts = sel_action
        .map(|a| if a.end_time > 0.0 { a.end_time } else { a.start_time })
        .or_else(|| sel_frame.map(|f| f.timestamp));
    if !payload.console.is_empty() {
        let mut nearby: Vec<&TraceConsoleEntry> = match anchor_ts {
            Some(ts) => payload
                .console
                .iter()
                .filter(|c| (c.time - ts).abs() <= 5_000.0)
                .collect(),
            None => Vec::new(),
        };
        if nearby.is_empty() {
            let start = payload.console.len().saturating_sub(10);
            nearby = payload.console[start..].iter().collect();
        }
        if !nearby.is_empty() {
            let _ = writeln!(md, "\n## Console Logs");
            for c in nearby.iter().take(12) {
                let _ = writeln!(
                    md,
                    "- `[{}]` {}",
                    c.message_type,
                    truncate_chars(&c.text, 300)
                );
            }
        }
    }

    // Nearby / failing network requests
    if !payload.network.is_empty() {
        let mut selected_net: Vec<&TraceNetworkEntry> = payload
            .network
            .iter()
            .filter(|n| {
                n.status >= 400
                    || n.failure_text.is_some()
                    || anchor_ts.is_some_and(|ts| (n.monotonic_time - ts).abs() <= 5_000.0)
            })
            .collect();
        if selected_net.is_empty() {
            let start = payload.network.len().saturating_sub(10);
            selected_net = payload.network[start..].iter().collect();
        }
        if !selected_net.is_empty() {
            let _ = writeln!(md, "\n## Network Requests");
            for n in selected_net.iter().take(12) {
                let status = if let Some(ref fail) = n.failure_text {
                    format!("FAIL ({fail})")
                } else {
                    n.status.to_string()
                };
                let _ = writeln!(
                    md,
                    "- `{} {}` {} ({:.0}ms)",
                    n.method, status, n.url, n.time_ms
                );
            }
        }
    }

    (
        redact_ai_prompt_secrets(&md),
        sel_action_idx,
        sel_frame_idx,
    )
}

fn parse_query_params(raw_query: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for pair in raw_query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(percent_decode(k), percent_decode(v));
    }
    out
}

pub(crate) fn is_allowed_host_header(
    headers: &HashMap<String, String>,
    bound_host: &str,
    bound_port: u16,
) -> bool {
    let Some(raw_host) = headers.get("host") else {
        return true;
    };
    let host = raw_host.trim().to_ascii_lowercase();
    let stripped_bound = bound_host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    let bound_with_port = if stripped_bound.contains(':') {
        format!("[{stripped_bound}]:{bound_port}")
    } else {
        format!("{stripped_bound}:{bound_port}")
    };
    host == bound_with_port
        || host == stripped_bound
        || host == format!("127.0.0.1:{bound_port}")
        || host == "127.0.0.1"
        || host == format!("localhost:{bound_port}")
        || host == "localhost"
        || host == format!("[::1]:{bound_port}")
        || host == "[::1]"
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
    let bound_host = Arc::new(opts.host);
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
                let host = Arc::clone(&bound_host);
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = tokio::time::timeout(
                        Duration::from_secs(15),
                        handle_trace_http(stream, &trace, &host, bound_port),
                    )
                    .await;
                });
            }
        }
    }
    Ok(())
}

async fn handle_trace_http(
    mut stream: TcpStream,
    trace: &LoadedTrace,
    bound_host: &str,
    bound_port: u16,
) -> anyhow::Result<()> {
    let (method, target, headers) = match read_http_request_head(&mut stream).await? {
        ParsedRequestHead::Eof => return Ok(()),
        ParsedRequestHead::BadRequest => {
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
        ParsedRequestHead::Valid {
            method,
            target,
            headers,
        } => (method, target, headers),
    };

    if !is_allowed_host_header(&headers, bound_host, bound_port) {
        write_http_resp(
            &mut stream,
            "403 Forbidden",
            "text/plain; charset=utf-8",
            &[],
            b"Forbidden: invalid Host header",
            false,
        )
        .await?;
        return Ok(());
    }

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

    let (raw_path_no_query, raw_query) = target.split_once('?').unwrap_or((target.as_str(), ""));
    let raw_path = raw_path_no_query.split('#').next().unwrap_or("/");
    let decoded = percent_decode(raw_path);

    if decoded == "/" || decoded == "/index.html" {
        return write_http_resp(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            &[
                ("Content-Security-Policy", TRACE_VIEWER_CSP),
                ("X-Frame-Options", "DENY"),
            ],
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
            &[("Cache-Control", "no-store")],
            trace.payload_json.as_bytes(),
            is_head,
        )
        .await;
    }

    if decoded == "/api/ai-prompt" {
        let q = parse_query_params(raw_query.split('#').next().unwrap_or(""));
        let action_idx = q.get("action").and_then(|v| v.parse::<usize>().ok());
        let frame_idx = q.get("frame").and_then(|v| v.parse::<usize>().ok());
        let (markdown, resolved_action, resolved_frame) =
            build_ai_prompt_markdown(&trace.payload, action_idx, frame_idx);
        if q.get("format").map(String::as_str) == Some("text") {
            return write_http_resp(
                &mut stream,
                "200 OK",
                "text/plain; charset=utf-8",
                &[("Cache-Control", "no-store")],
                markdown.as_bytes(),
                is_head,
            )
            .await;
        }
        let body = serde_json::to_vec(&json!({
            "markdown": markdown,
            "actionIndex": resolved_action,
            "frameIndex": resolved_frame,
            "redacted": true,
        }))?;
        return write_http_resp(
            &mut stream,
            "200 OK",
            "application/json; charset=utf-8",
            &[("Cache-Control", "no-store")],
            &body,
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

enum ParsedRequestHead {
    Eof,
    BadRequest,
    Valid {
        method: String,
        target: String,
        headers: HashMap<String, String>,
    },
}

async fn read_http_request_head(stream: &mut TcpStream) -> anyhow::Result<ParsedRequestHead> {
    let mut raw = Vec::with_capacity(1024);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(if raw.is_empty() {
                ParsedRequestHead::Eof
            } else {
                ParsedRequestHead::BadRequest
            });
        }
        raw.extend_from_slice(&tmp[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if raw.len() > MAX_REQUEST_HEADER_BYTES {
            return Ok(ParsedRequestHead::BadRequest);
        }
    };
    let text = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = text.split("\r\n");
    let Some(first_line) = lines.next().filter(|l| !l.trim().is_empty()) else {
        return Ok(ParsedRequestHead::BadRequest);
    };
    let mut parts = first_line.split_whitespace();
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return Ok(ParsedRequestHead::BadRequest);
    };
    if !version.starts_with("HTTP/") || parts.next().is_some() {
        return Ok(ParsedRequestHead::BadRequest);
    }
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Ok(ParsedRequestHead::Valid {
        method: method.to_string(),
        target: target.to_string(),
        headers,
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
        for &count in counts.iter().skip(1) {
            left <<= 1;
            left -= i32::from(count);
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
  .btn { background: #21262d; border: 1px solid var(--border); color: var(--text); border-radius: 6px; padding: 5px 10px; font-size: 12px; font-weight: 600; cursor: pointer; font-family: var(--sans); }
  .btn:hover:not(:disabled) { border-color: var(--accent); }
  .btn:disabled { opacity: 0.45; cursor: not-allowed; }
  .btn-ai { background: rgba(63,185,80,0.16); border-color: var(--ok); color: var(--ok); }
  .btn-ai:hover:not(:disabled) { background: rgba(63,185,80,0.26); }
  .scrubber-bar { display: flex; align-items: center; gap: 10px; padding: 7px 16px; background: var(--panel); border-bottom: 1px solid var(--border); flex-wrap: wrap; }
  .scrubber-controls { display: flex; align-items: center; gap: 6px; }
  .scrubber-slider { flex: 1; min-width: 180px; accent-color: var(--accent); cursor: pointer; }
  .scrubber-readout { font-family: var(--mono); font-size: 11.5px; color: var(--muted); white-space: nowrap; }
  .speed-select { background: #21262d; border: 1px solid var(--border); color: var(--text); border-radius: 6px; padding: 4px 6px; font-size: 11.5px; font-family: var(--mono); }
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
  .preview-stage { position: relative; display: inline-block; max-width: 100%; max-height: 100%; line-height: 0; }
  .preview-stage img { display: block; max-width: 100%; max-height: calc(100vh - 430px); min-height: 120px; border: 1px solid var(--border); border-radius: 4px; }
  .highlight-box { position: absolute; border: 2px solid #f59e0b; background: rgba(245,158,11,0.18); box-shadow: 0 0 0 1px rgba(0,0,0,0.55); pointer-events: none; border-radius: 2px; }
  .highlight-label { position: absolute; left: 0; top: -20px; background: #f59e0b; color: #0d1117; font-family: var(--mono); font-size: 10.5px; font-weight: 700; padding: 1px 5px; border-radius: 3px; white-space: nowrap; max-width: 280px; overflow: hidden; text-overflow: ellipsis; line-height: 1.4; }
  .inspector { height: 260px; border-top: 1px solid var(--border); display: flex; flex-direction: column; background: var(--panel); }
  .tabs { display: flex; border-bottom: 1px solid var(--border); padding: 0 8px; gap: 4px; overflow-x: auto; }
  .tab { background: none; border: none; color: var(--muted); padding: 8px 12px; cursor: pointer; font-size: 12px; border-bottom: 2px solid transparent; white-space: nowrap; }
  .tab.active { color: var(--text); border-bottom-color: var(--accent); }
  .tab-body { flex: 1; overflow: auto; padding: 10px 14px; font-family: var(--mono); font-size: 12px; }
  .kv { margin-bottom: 6px; }
  .kv-key { color: var(--muted); margin-right: 6px; }
  pre { margin: 6px 0; padding: 8px; background: var(--bg); border: 1px solid var(--border); border-radius: 4px; overflow: auto; white-space: pre-wrap; word-break: break-word; }
  .log-row, .net-row { padding: 4px 6px; border-bottom: 1px solid rgba(48,54,61,0.4); display: flex; gap: 10px; border-radius: 3px; }
  .sync-current { background: rgba(88,166,255,0.12); border-left: 2px solid var(--accent); }
  .lvl-error { color: var(--err); }
  .lvl-warning, .lvl-warn { color: var(--warn); }
  .empty { color: var(--muted); font-style: italic; }
  .toast { position: fixed; bottom: 16px; right: 16px; background: var(--panel); border: 1px solid var(--ok); color: var(--text); padding: 8px 14px; border-radius: 8px; font-size: 12px; font-weight: 600; box-shadow: 0 6px 20px rgba(0,0,0,0.45); opacity: 0; pointer-events: none; transition: opacity 0.18s ease; z-index: 60; }
  .toast.show { opacity: 1; }
  .toast.err { border-color: var(--err); color: var(--err); }
</style>
</head>
<body>
<header>
  <div class="title-wrap">
    <span class="title" id="trace-title">PlayRight Trace Viewer</span>
    <span class="badge" id="trace-browser"></span>
    <span class="badge" id="trace-viewport"></span>
  </div>
  <div class="title-wrap">
    <div class="title-wrap" id="trace-stats"></div>
    <button class="btn btn-ai" id="btn-copy-ai" title="Copy redacted debug context for AI assistants">Copy Prompt for AI</button>
  </div>
</header>
<div class="scrubber-bar" id="scrubber-bar">
  <div class="scrubber-controls">
    <button class="btn" id="btn-prev" title="Previous frame [Left Arrow]">Prev</button>
    <button class="btn" id="btn-play" title="Play / Pause [Space]">Play</button>
    <button class="btn" id="btn-next" title="Next frame [Right Arrow]">Next</button>
    <select class="speed-select" id="play-speed" aria-label="Playback speed">
      <option value="0.5">0.5x</option>
      <option value="1" selected>1x</option>
      <option value="2">2x</option>
    </select>
  </div>
  <input type="range" class="scrubber-slider" id="timeline-slider" min="0" max="0" value="0" aria-label="Time-travel timeline scrubber" />
  <span class="scrubber-readout" id="scrubber-readout">0 / 0</span>
</div>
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
<div class="toast" id="toast"></div>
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

  let toastTimer = null;
  function showToast(msg, isErr) {
    const t = document.getElementById('toast');
    t.textContent = msg;
    t.className = 'toast show' + (isErr ? ' err' : '');
    if (toastTimer) clearTimeout(toastTimer);
    toastTimer = setTimeout(() => { t.className = 'toast'; }, 2400);
  }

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
  let playing = false;
  let playTimer = null;
  let cachedPrompt = '';
  let cachedPromptKey = '';

  const baseTs = (function () {
    const candidates = [];
    if (TRACE.actions.length > 0) candidates.push(TRACE.actions[0].startTime);
    if (TRACE.frames.length > 0) candidates.push(TRACE.frames[0].timestamp);
    return candidates.length > 0 ? Math.min.apply(null, candidates) : 0;
  })();

  function activeTimestamp() {
    if (selectedFrameIdx >= 0 && TRACE.frames[selectedFrameIdx]) {
      return TRACE.frames[selectedFrameIdx].timestamp;
    }
    if (selectedActionIdx >= 0 && TRACE.actions[selectedActionIdx]) {
      const a = TRACE.actions[selectedActionIdx];
      return a.endTime || a.startTime;
    }
    return baseTs;
  }

  function nearestFrameForAction(act) {
    if (TRACE.frames.length === 0 || !act) return -1;
    if (act.callId) {
      const byCall = TRACE.frames.findIndex((f) => f.callId === act.callId);
      if (byCall >= 0) return byCall;
    }
    const ts = act.endTime || act.startTime;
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

  function nearestActionForFrame(frame) {
    if (TRACE.actions.length === 0 || !frame) return -1;
    if (frame.callId) {
      const byCall = TRACE.actions.findIndex((a) => a.callId === frame.callId);
      if (byCall >= 0) return byCall;
    }
    let best = 0;
    let bestDiff = Math.abs((TRACE.actions[0].endTime || TRACE.actions[0].startTime) - frame.timestamp);
    for (let i = 1; i < TRACE.actions.length; i++) {
      const a = TRACE.actions[i];
      const diff = Math.abs((a.endTime || a.startTime) - frame.timestamp);
      if (diff < bestDiff) {
        best = i;
        bestDiff = diff;
      }
    }
    return best;
  }

  function stepCount() {
    return TRACE.frames.length > 0 ? TRACE.frames.length : TRACE.actions.length;
  }

  function currentStepIdx() {
    return TRACE.frames.length > 0 ? selectedFrameIdx : selectedActionIdx;
  }

  function selectStep(idx) {
    const total = stepCount();
    if (total === 0) return;
    const clamped = Math.max(0, Math.min(total - 1, idx));
    if (TRACE.frames.length > 0) {
      selectedFrameIdx = clamped;
      const syncedAct = nearestActionForFrame(TRACE.frames[clamped]);
      if (syncedAct >= 0) selectedActionIdx = syncedAct;
    } else {
      selectedActionIdx = clamped;
    }
    renderAll();
  }

  function stopPlayback() {
    playing = false;
    if (playTimer) {
      clearInterval(playTimer);
      playTimer = null;
    }
    const playBtn = document.getElementById('btn-play');
    if (playBtn) playBtn.textContent = 'Play';
  }

  function togglePlayback() {
    if (playing) {
      stopPlayback();
      return;
    }
    const total = stepCount();
    if (total <= 1) return;
    if (currentStepIdx() >= total - 1) selectStep(0);
    playing = true;
    document.getElementById('btn-play').textContent = 'Pause';
    const speed = parseFloat(document.getElementById('play-speed').value) || 1;
    const intervalMs = Math.max(120, Math.round(650 / speed));
    playTimer = setInterval(() => {
      const cur = currentStepIdx();
      if (cur >= stepCount() - 1) {
        stopPlayback();
        return;
      }
      selectStep(cur + 1);
    }, intervalMs);
  }

  function renderScrubber() {
    const total = stepCount();
    const cur = Math.max(0, currentStepIdx());
    const slider = document.getElementById('timeline-slider');
    slider.max = String(Math.max(0, total - 1));
    slider.value = String(cur);
    slider.disabled = total === 0;
    document.getElementById('btn-prev').disabled = total === 0 || cur <= 0;
    document.getElementById('btn-next').disabled = total === 0 || cur >= total - 1;
    document.getElementById('btn-play').disabled = total <= 1;

    const relMs = Math.max(0, Math.round(activeTimestamp() - baseTs));
    const unit = TRACE.frames.length > 0 ? 'Frame' : 'Step';
    document.getElementById('scrubber-readout').textContent =
      total > 0 ? '+' + relMs + 'ms · ' + unit + ' ' + (cur + 1) + ' / ' + total : 'No timeline entries';
  }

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
        stopPlayback();
        selectStep(idx);
      });
      strip.appendChild(btn);
    });
    const activeThumb = strip.querySelector('.thumb.active');
    if (activeThumb) activeThumb.scrollIntoView({ inline: 'nearest', block: 'nearest' });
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
      const targetText = act.locator || act.selector || (act.params && act.params.selector) || (act.params && act.params.url) || '';
      const label = act.title ? act.title : act.apiName + (targetText ? ' ' + targetText : '');
      row.appendChild(el('span', 'action-name', label));
      row.appendChild(el('span', 'action-dur', Math.round(act.durationMs) + 'ms'));
      row.addEventListener('click', () => {
        stopPlayback();
        selectedActionIdx = idx;
        if (TRACE.frames.length > 0) {
          selectedFrameIdx = nearestFrameForAction(act);
        }
        renderAll();
      });
      list.appendChild(row);
    });
    const selRow = list.querySelector('.action-row.selected');
    if (selRow) selRow.scrollIntoView({ block: 'nearest' });
  }

  function renderPreview() {
    const pane = document.getElementById('preview-pane');
    clear(pane);
    if (selectedFrameIdx >= 0 && TRACE.frames[selectedFrameIdx]) {
      const frame = TRACE.frames[selectedFrameIdx];
      const act = selectedActionIdx >= 0 ? TRACE.actions[selectedActionIdx] : null;
      const stage = el('div', 'preview-stage');
      const img = document.createElement('img');
      img.src = frame.resourceUrl;
      img.alt = 'Trace screenshot';
      stage.appendChild(img);

      const box = frame.box || (act && act.box) || null;
      const vw = (TRACE.metadata.viewport && TRACE.metadata.viewport.width) || frame.width || 0;
      const vh = (TRACE.metadata.viewport && TRACE.metadata.viewport.height) || frame.height || 0;
      if (box && vw > 0 && vh > 0 && box.width > 0 && box.height > 0) {
        const hl = el('div', 'highlight-box');
        hl.style.left = ((box.x / vw) * 100) + '%';
        hl.style.top = ((box.y / vh) * 100) + '%';
        hl.style.width = ((box.width / vw) * 100) + '%';
        hl.style.height = ((box.height / vh) * 100) + '%';
        const lblText = (act && (act.locator || act.selector || act.apiName)) || 'target';
        hl.appendChild(el('span', 'highlight-label', lblText));
        stage.appendChild(hl);
      }
      pane.appendChild(stage);
    } else {
      pane.appendChild(el('span', 'empty', 'No preview frame available.'));
    }
  }

  async function fetchAiPrompt() {
    const key = String(selectedActionIdx) + ':' + String(selectedFrameIdx);
    if (cachedPrompt && cachedPromptKey === key) return cachedPrompt;
    const qs = [];
    if (selectedActionIdx >= 0) qs.push('action=' + encodeURIComponent(String(selectedActionIdx)));
    if (selectedFrameIdx >= 0) qs.push('frame=' + encodeURIComponent(String(selectedFrameIdx)));
    const url = '/api/ai-prompt' + (qs.length ? '?' + qs.join('&') : '');
    const res = await fetch(url, { cache: 'no-store' });
    if (!res.ok) throw new Error('HTTP ' + res.status);
    const data = await res.json();
    cachedPrompt = data.markdown || '';
    cachedPromptKey = key;
    return cachedPrompt;
  }

  async function copyAiPrompt() {
    try {
      const md = await fetchAiPrompt();
      if (navigator.clipboard && navigator.clipboard.writeText) {
        await navigator.clipboard.writeText(md);
        showToast('Copied redacted AI prompt to clipboard', false);
      } else {
        activeTab = 'ai';
        renderTabs();
        renderInspector();
        showToast('Opened AI Prompt tab (clipboard unavailable)', false);
      }
    } catch (err) {
      showToast('Failed to copy AI prompt: ' + String(err.message || err), true);
    }
  }

  const TABS = [
    { id: 'call', label: 'Call' },
    { id: 'dom', label: 'DOM / ARIA' },
    { id: 'console', label: 'Console (' + TRACE.console.length + ')' },
    { id: 'network', label: 'Network (' + TRACE.network.length + ')' },
    { id: 'snapshots', label: 'Snapshots (' + TRACE.snapshots.length + ')' },
    { id: 'errors', label: 'Errors (' + TRACE.errors.length + ')' },
    { id: 'ai', label: 'AI Prompt' },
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
    const ts = activeTimestamp();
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
      if (act.locator) addKv('Locator', act.locator);
      if (act.selector) addKv('Selector', act.selector);
      if (act.pageUrl) addKv('URL', act.pageUrl);
      if (act.box) {
        addKv(
          'Box',
          'x=' + Math.round(act.box.x) + ' y=' + Math.round(act.box.y) + ' w=' + Math.round(act.box.width) + ' h=' + Math.round(act.box.height)
        );
      }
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
    } else if (activeTab === 'dom') {
      const act = TRACE.actions[selectedActionIdx];
      const snap = act && act.callId ? TRACE.snapshots.find((s) => s.callId === act.callId) : null;
      const domSnippet = (act && act.domSnippet) || (snap && snap.domSnippet) || null;
      const ariaSnapshot = (act && act.ariaSnapshot) || (snap && snap.ariaSnapshot) || null;
      if (!domSnippet && !ariaSnapshot) {
        body.appendChild(el('div', 'empty', 'No DOM or ARIA snippet recorded for this step.'));
        return;
      }
      if (domSnippet) {
        body.appendChild(el('div', 'kv-key', 'DOM Snippet:'));
        body.appendChild(el('pre', '', domSnippet));
      }
      if (ariaSnapshot) {
        body.appendChild(el('div', 'kv-key', 'ARIA Snapshot:'));
        body.appendChild(el('pre', '', ariaSnapshot));
      }
    } else if (activeTab === 'console') {
      if (TRACE.console.length === 0) {
        body.appendChild(el('div', 'empty', 'No console messages recorded.'));
        return;
      }
      TRACE.console.forEach((c) => {
        const near = Math.abs(c.time - ts) <= 1500;
        const row = el('div', 'log-row lvl-' + c.messageType + (near ? ' sync-current' : ''));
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
        const near = Math.abs(n.monotonicTime - ts) <= 1500;
        const row = el(
          'div',
          'net-row' + (n.status >= 400 || n.status < 0 ? ' lvl-error' : '') + (near ? ' sync-current' : '')
        );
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
    } else if (activeTab === 'ai') {
      const pre = el('pre', '', 'Loading redacted AI prompt...');
      body.appendChild(pre);
      fetchAiPrompt()
        .then((md) => { pre.textContent = md; })
        .catch((err) => { pre.textContent = 'Error loading AI prompt: ' + String(err.message || err); });
    }
  }

  function renderAll() {
    renderScrubber();
    renderFilmstrip();
    renderActions();
    renderPreview();
    renderTabs();
    renderInspector();
  }

  document.getElementById('btn-prev').addEventListener('click', () => {
    stopPlayback();
    selectStep(currentStepIdx() - 1);
  });
  document.getElementById('btn-next').addEventListener('click', () => {
    stopPlayback();
    selectStep(currentStepIdx() + 1);
  });
  document.getElementById('btn-play').addEventListener('click', togglePlayback);
  document.getElementById('play-speed').addEventListener('change', () => {
    if (playing) {
      stopPlayback();
      togglePlayback();
    }
  });
  document.getElementById('timeline-slider').addEventListener('input', (ev) => {
    stopPlayback();
    selectStep(Number(ev.target.value));
  });
  document.getElementById('btn-copy-ai').addEventListener('click', copyAiPrompt);

  document.addEventListener('keydown', (ev) => {
    if (ev.metaKey || ev.ctrlKey || ev.altKey) return;
    const tag = ev.target && ev.target.tagName ? ev.target.tagName.toLowerCase() : '';
    if (tag === 'input' || tag === 'textarea' || tag === 'select') return;
    if (ev.key === 'ArrowLeft') {
      ev.preventDefault();
      stopPlayback();
      selectStep(currentStepIdx() - 1);
    } else if (ev.key === 'ArrowRight') {
      ev.preventDefault();
      stopPlayback();
      selectStep(currentStepIdx() + 1);
    } else if (ev.key === ' ') {
      ev.preventDefault();
      togglePlayback();
    }
  });

  renderAll();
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

    #[test]
    fn trace_viewer_html_contains_zero_inner_html() {
        assert!(!TRACE_VIEWER_HTML.contains("innerHTML"));
        assert!(!TRACE_VIEWER_HTML.contains("outerHTML"));
        assert!(!TRACE_VIEWER_HTML.contains("insertAdjacentHTML"));
        assert!(TRACE_VIEWER_HTML.contains("Copy Prompt for AI"));
        assert!(TRACE_VIEWER_HTML.contains("timeline-slider"));
    }

    #[test]
    fn host_header_guard_blocks_dns_rebinding() {
        let mut ok = HashMap::new();
        ok.insert("host".to_string(), "127.0.0.1:9324".to_string());
        assert!(is_allowed_host_header(&ok, "127.0.0.1", 9324));

        let mut localhost = HashMap::new();
        localhost.insert("host".to_string(), "localhost:9324".to_string());
        assert!(is_allowed_host_header(&localhost, "127.0.0.1", 9324));

        let mut evil = HashMap::new();
        evil.insert("host".to_string(), "evil.rebind.example:9324".to_string());
        assert!(!is_allowed_host_header(&evil, "127.0.0.1", 9324));
    }

    #[test]
    fn ai_prompt_redactor_scrubs_all_secret_classes_with_zero_leaks() {
        let jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
        let stripe_key = concat!("sk_", "live_", "51NxSecretStripeKeyValue123456");
        let gh_token = concat!("ghp_", "1234567890abcdefghijklmnopqrstuvwxyz");
        let google_key = concat!("AIza", "SyD-ExampleSecretGoogleApiKey12345");
        let slack_token = concat!("xoxb-", "1234567890-abcdef123456");
        let aws_key = concat!("AKIA", "IOSFODNN7EXAMPLE");
        let bearer_tok = "super_secret_bearer_value_999";
        let cookie_val = "session_secret_cookie_xyz";
        let pw_val = "MyUltraSecretPass123!";
        let url_tok = "query_secret_tok_777";
        let api_hdr_val = "x_api_secret_header_555";
        let pem_body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSj";

        let trace_ndjson = format!(
            concat!(
                "{{\"type\":\"context-options\",\"version\":7,\"browserName\":\"chromium\",\"title\":\"Auth Failure\",\"wallTime\":1700000000000,\"monotonicTime\":10.0,\"options\":{{\"viewport\":{{\"width\":1280,\"height\":720}}}}}}\n",
                "{{\"type\":\"before\",\"callId\":\"call@1\",\"startTime\":12.0,\"class\":\"Locator\",\"method\":\"fill\",\"apiName\":\"locator.fill\",\"locator\":\"getByLabel(\\\"Password\\\")\",\"selector\":\"input[type=password]\",\"pageUrl\":\"https://admin:{pw_val}@app.example.com/login?token={url_tok}\",\"params\":{{\"selector\":\"input[type=password]\",\"value\":\"{pw_val}\",\"apiKey\":\"{stripe_key}\"}}}}\n",
                "{{\"type\":\"after\",\"callId\":\"call@1\",\"endTime\":45.0,\"box\":{{\"x\":100,\"y\":200,\"width\":320,\"height\":40}},\"domSnippet\":\"<input type=\\\"password\\\" name=\\\"password\\\" value=\\\"{pw_val}\\\" />\",\"ariaSnapshot\":\"- textbox \\\"Password\\\"\",\"error\":{{\"name\":\"Error\",\"message\":\"401 Unauthorized: Bearer {bearer_tok} jwt={jwt} stripe={stripe_key} gh={gh_token} google={google_key} slack={slack_token} aws={aws_key}\",\"stack\":\"Authorization: Bearer {bearer_tok}\\nCookie: sid={cookie_val}\\nX-API-Key: {api_hdr_val}\\n-----BEGIN RSA PRIVATE KEY-----\\n{pem_body}\\n-----END RSA PRIVATE KEY-----\"}}}}\n",
                "{{\"type\":\"console\",\"time\":25.0,\"messageType\":\"error\",\"text\":\"Set-Cookie: sid={cookie_val} password={pw_val} token={url_tok}\"}}\n",
                "{{\"type\":\"screencast-frame\",\"pageId\":\"page@1\",\"callId\":\"call@1\",\"sha1\":\"frame1.jpeg\",\"width\":1280,\"height\":720,\"timestamp\":45.0,\"box\":{{\"x\":100,\"y\":200,\"width\":320,\"height\":40}}}}\n"
            ),
            pw_val = pw_val,
            url_tok = url_tok,
            stripe_key = stripe_key,
            bearer_tok = bearer_tok,
            jwt = jwt,
            gh_token = gh_token,
            google_key = google_key,
            slack_token = slack_token,
            aws_key = aws_key,
            cookie_val = cookie_val,
            api_hdr_val = api_hdr_val,
            pem_body = pem_body,
        );
        let network_ndjson = format!(
            "{{\"type\":\"resource-snapshot\",\"snapshot\":{{\"request\":{{\"method\":\"POST\",\"url\":\"https://api.example.com/auth?token={url_tok}\"}},\"response\":{{\"status\":401,\"statusText\":\"Unauthorized\",\"content\":{{\"size\":64,\"mimeType\":\"application/json\"}}}},\"time\":12,\"_monotonicTime\":40.0}}}}\n"
        );
        let zip = build_store_zip(&[
            ("trace.trace", trace_ndjson.as_bytes()),
            ("trace.network", network_ndjson.as_bytes()),
            ("resources/frame1.jpeg", b"\xFF\xD8\xFF\xE0fakejpeg"),
        ]);

        let loaded = LoadedTrace::from_zip_bytes(&zip, "auth-fail.zip").unwrap();
        assert_eq!(loaded.payload.actions[0].box_rect, Some(TraceBoundingBox { x: 100.0, y: 200.0, width: 320.0, height: 40.0 }));
        assert_eq!(loaded.payload.frames[0].call_id.as_deref(), Some("call@1"));
        assert!(loaded.payload.actions[0].dom_snippet.is_some());
        assert!(loaded.payload.actions[0].aria_snapshot.is_some());

        let (prompt, act_idx, frame_idx) = build_ai_prompt_markdown(&loaded.payload, Some(0), Some(0));
        assert_eq!(act_idx, Some(0));
        assert_eq!(frame_idx, Some(0));
        assert!(prompt.contains("# PlayRight Debug Context"));
        assert!(prompt.contains("locator.fill"));
        assert!(prompt.contains("[REDACTED"));

        for secret in [
            jwt,
            stripe_key,
            gh_token,
            google_key,
            slack_token,
            aws_key,
            bearer_tok,
            cookie_val,
            pw_val,
            url_tok,
            api_hdr_val,
            pem_body,
        ] {
            assert!(
                !prompt.contains(secret),
                "AI prompt leaked secret `{secret}`:\n{prompt}"
            );
        }
    }
}
