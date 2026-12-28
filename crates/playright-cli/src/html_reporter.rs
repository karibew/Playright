//! Self-contained Playwright-compatible `html` reporter and `show-report` HTTP server (#67).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::local_http::{
    browser_open_url, format_host_url, open_in_os_browser, percent_decode,
    read_http_request_head, write_static_http_resp as write_http_resp, ParsedRequestHead,
};
use crate::test_runner::TestResultEvent;

pub(crate) const DEFAULT_REPORT_DIR: &str = "playwright-report";
pub(crate) const DEFAULT_SHOW_REPORT_HOST: &str = "127.0.0.1";
pub(crate) const DEFAULT_SHOW_REPORT_PORT: u16 = 9323;

const REPORT_CONN_LIMIT: usize = 64;
const MAX_REQUEST_HEADER_BYTES: usize = 32 * 1024;
const REPORT_DATA_PLACEHOLDER: &str = "__PLAYRIGHT_REPORT_JSON__";

/// When to automatically open the generated HTML report in a browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum HtmlOpenMode {
    Always,
    Never,
    #[default]
    OnFailure,
}

impl HtmlOpenMode {
    pub(crate) fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "always" => Self::Always,
            "never" => Self::Never,
            "on-failure" => Self::OnFailure,
            _ => Self::OnFailure,
        }
    }

    /// Returns whether the report should auto-open after a test run (never in CI).
    pub(crate) fn should_open(self, has_failures: bool, is_ci: bool) -> bool {
        if is_ci {
            return false;
        }
        match self {
            Self::Always => true,
            Self::Never => false,
            Self::OnFailure => has_failures,
        }
    }
}

/// Resolved configuration for Playwright's `html` reporter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HtmlReporterOptions {
    pub(crate) output_folder: PathBuf,
    pub(crate) open: HtmlOpenMode,
    pub(crate) host: String,
    pub(crate) port: u16,
}

impl HtmlReporterOptions {
    pub(crate) fn default_for_cwd(cwd: &Path) -> Self {
        Self {
            output_folder: cwd.join(DEFAULT_REPORT_DIR),
            open: HtmlOpenMode::OnFailure,
            host: DEFAULT_SHOW_REPORT_HOST.to_string(),
            port: DEFAULT_SHOW_REPORT_PORT,
        }
    }

    /// Resolves HTML reporter options from config tuple options and standard Playwright env vars:
    /// `outputFolder` / `PLAYWRIGHT_HTML_REPORT`, `open` / `PLAYWRIGHT_HTML_OPEN`,
    /// `host` / `PLAYWRIGHT_HTML_HOST`, `port` / `PLAYWRIGHT_HTML_PORT`.
    pub(crate) fn resolve(
        raw_opts: Option<&serde_json::Value>,
        config_dir: &Path,
        cwd: &Path,
        env: &impl Fn(&str) -> Option<String>,
    ) -> Self {
        let opt_str = |key: &str| -> Option<String> {
            raw_opts
                .and_then(|o| o.get(key))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };

        let output_folder = opt_str("outputFolder")
            .map(|d| config_dir.join(d))
            .or_else(|| {
                env("PLAYWRIGHT_HTML_REPORT")
                    .filter(|d| !d.is_empty())
                    .map(|d| cwd.join(d))
            })
            .unwrap_or_else(|| cwd.join(DEFAULT_REPORT_DIR));

        let open = opt_str("open")
            .or_else(|| env("PLAYWRIGHT_HTML_OPEN").filter(|s| !s.is_empty()))
            .map(|s| HtmlOpenMode::parse(&s))
            .unwrap_or(HtmlOpenMode::OnFailure);

        let host = opt_str("host")
            .or_else(|| env("PLAYWRIGHT_HTML_HOST").filter(|s| !s.is_empty()))
            .unwrap_or_else(|| DEFAULT_SHOW_REPORT_HOST.to_string());

        let opt_port = raw_opts.and_then(|o| o.get("port")).and_then(|v| {
            v.as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u16>().ok()))
        });
        let port = opt_port
            .or_else(|| {
                env("PLAYWRIGHT_HTML_PORT")
                    .and_then(|s| s.trim().parse::<u16>().ok())
            })
            .unwrap_or(DEFAULT_SHOW_REPORT_PORT);

        Self {
            output_folder,
            open,
            host,
            port,
        }
    }
}

/// CLI options for `playright show-report`.
#[derive(Debug, Clone)]
pub struct ShowReportOpts {
    pub report_dir: Option<PathBuf>,
    pub host: String,
    pub port: u16,
    pub no_open: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HtmlReportPayload {
    generated_at_ms: u64,
    playright_version: String,
    stats: HtmlReportStats,
    projects: Vec<String>,
    metadata: serde_json::Map<String, serde_json::Value>,
    tests: Vec<HtmlTestEntry>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HtmlReportStats {
    total: usize,
    passed: usize,
    failed: usize,
    flaky: usize,
    skipped: usize,
    interrupted: usize,
    duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    daemon_total_rss_mb: Option<f64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HtmlAttachment {
    name: String,
    content_type: String,
    path: String,
    size_bytes: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HtmlNearMatch {
    ref_id: u32,
    role: String,
    name: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HtmlTelemetryEntry {
    kind: String,
    text: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HtmlTestEntry {
    id: usize,
    file: String,
    line: u32,
    title: String,
    title_path: Vec<String>,
    project_name: String,
    engine: String,
    status: String,
    retry: usize,
    repeat_each_index: usize,
    duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_stack: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    locator: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    actual: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    near_matches: Vec<HtmlNearMatch>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<HtmlAttachment>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    telemetry: Vec<HtmlTelemetryEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stdout: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stderr: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnosis: Option<crate::flake_diagnosis::FlakeDiagnosis>,
}

/// Generates a self-contained HTML report (`index.html` + copied attachments in `data/`)
/// inside `output_folder` and returns the path to `index.html`.
pub(crate) fn write_html_report(
    output_folder: &Path,
    results: &[TestResultEvent],
    elapsed_ms: u64,
    total_rss_mb: Option<f64>,
    base_dir: &Path,
    metadata: &serde_json::Map<String, serde_json::Value>,
) -> anyhow::Result<PathBuf> {
    fs::create_dir_all(output_folder).with_context(|| {
        format!(
            "failed to create HTML report directory {}",
            output_folder.display()
        )
    })?;

    let data_dir = output_folder.join("data");
    if data_dir.is_dir() {
        let _ = fs::remove_dir_all(&data_dir);
    }
    let html = build_html_report(
        results,
        elapsed_ms,
        total_rss_mb,
        base_dir,
        metadata,
        Some(&data_dir),
    )?;

    let index_path = output_folder.join("index.html");
    write_atomic(&index_path, html.as_bytes()).with_context(|| {
        format!(
            "failed to write HTML report to {}",
            index_path.display()
        )
    })?;
    Ok(index_path)
}

/// Builds the full self-contained HTML document for `results`.
/// When `copy_data_dir` is `Some(dir)`, existing attachment files referenced by test results
/// (failure screenshots, visual diff images) are copied into `dir` using content-addressed names.
pub(crate) fn build_html_report(
    results: &[TestResultEvent],
    elapsed_ms: u64,
    total_rss_mb: Option<f64>,
    base_dir: &Path,
    metadata: &serde_json::Map<String, serde_json::Value>,
    copy_data_dir: Option<&Path>,
) -> anyhow::Result<String> {
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut flaky = 0usize;
    let mut skipped = 0usize;
    let mut interrupted = 0usize;
    let mut project_set: BTreeSet<String> = BTreeSet::new();
    let mut tests = Vec::with_capacity(results.len());

    for (id, r) in results.iter().enumerate() {
        let status = match r.status.as_str() {
            "passed" if r.retry > 0 => {
                flaky += 1;
                "flaky"
            }
            "passed" => {
                passed += 1;
                "passed"
            }
            "skipped" => {
                skipped += 1;
                "skipped"
            }
            "interrupted" => {
                interrupted += 1;
                "interrupted"
            }
            _ => {
                failed += 1;
                "failed"
            }
        };

        if !r.project_name.is_empty() {
            project_set.insert(r.project_name.clone());
        }

        let (error_message, error_stack) = match r.error_message.as_deref() {
            Some(raw) => split_error_and_stack(&strip_ansi(raw)),
            None => (None, None),
        };

        let mut attachments = Vec::new();
        if let Some(data_dir) = copy_data_dir {
            if let Some(ref som) = r.failure_som_path {
                if let Some(att) = copy_attachment_to_data(som, "Failure Screenshot (SoM)", data_dir)
                {
                    attachments.push(att);
                }
            }
            if let Some(ref dp) = r.diff_paths {
                if let Some(att) = copy_attachment_to_data(&dp.expected, "Expected", data_dir) {
                    attachments.push(att);
                }
                if let Some(att) = copy_attachment_to_data(&dp.actual, "Actual", data_dir) {
                    attachments.push(att);
                }
                if let Some(ref d) = dp.diff {
                    if let Some(att) = copy_attachment_to_data(d, "Diff", data_dir) {
                        attachments.push(att);
                    }
                }
            }
            for item in &r.attachments {
                if let Some(ref src_path) = item.path {
                    if let Some(mut att) = copy_attachment_to_data(src_path, &item.name, data_dir) {
                        if !item.content_type.is_empty() {
                            att.content_type = item.content_type.clone();
                        }
                        attachments.push(att);
                    }
                }
            }
        }

        let mut telemetry = Vec::new();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        for ev in &r.telemetry_events {
            let kind = &ev["kind"];
            let kind_type = kind["type"].as_str().unwrap_or("");
            match kind_type {
                "http_failure" => {
                    let text = format!(
                        "HTTP {} {} {} {}",
                        kind["status"],
                        kind["method"].as_str().unwrap_or(""),
                        kind["url"].as_str().unwrap_or(""),
                        kind["body_preview"].as_str().unwrap_or("")
                    )
                    .trim()
                    .to_string();
                    telemetry.push(HtmlTelemetryEntry {
                        kind: "network".to_string(),
                        text,
                    });
                }
                "console_error" | "uncaught_error" => {
                    let msg = strip_ansi(kind["message"].as_str().unwrap_or(""));
                    if !msg.is_empty() {
                        stderr.push(msg.clone());
                        telemetry.push(HtmlTelemetryEntry {
                            kind: "error".to_string(),
                            text: msg,
                        });
                    }
                }
                "console_log" | "console_info" | "console_warn" => {
                    let msg = strip_ansi(kind["message"].as_str().unwrap_or(""));
                    if !msg.is_empty() {
                        stdout.push(msg.clone());
                        telemetry.push(HtmlTelemetryEntry {
                            kind: "console".to_string(),
                            text: msg,
                        });
                    }
                }
                other if !other.is_empty() => {
                    telemetry.push(HtmlTelemetryEntry {
                        kind: other.to_string(),
                        text: strip_ansi(&kind.to_string()),
                    });
                }
                _ => {}
            }
        }

        let near_matches = r
            .near_matches
            .as_ref()
            .map(|list| {
                list.iter()
                    .map(|m| HtmlNearMatch {
                        ref_id: m.ref_id,
                        role: m.role.clone(),
                        name: m.name.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default();

        tests.push(HtmlTestEntry {
            id,
            file: rel_posix_path(&r.file, base_dir),
            line: r.line,
            title: r.title.clone(),
            title_path: if r.title_path.is_empty() {
                vec![r.title.clone()]
            } else {
                r.title_path.clone()
            },
            project_name: r.project_name.clone(),
            engine: r.engine.clone(),
            status: status.to_string(),
            retry: r.retry,
            repeat_each_index: r.repeat_each_index,
            duration_ms: r.duration_ms,
            error_message,
            error_stack,
            error_location: r
                .error_location
                .as_deref()
                .map(|loc| rel_posix_path(loc, base_dir)),
            locator: r.locator.as_deref().map(strip_ansi),
            expected: r.expected.as_deref().map(strip_ansi),
            actual: r.actual.as_deref().map(strip_ansi),
            near_matches,
            attachments,
            telemetry,
            stdout,
            stderr,
            diagnosis: r
                .diagnosis
                .clone()
                .or_else(|| crate::flake_diagnosis::diagnose(r)),
        });
    }

    let generated_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    let payload = HtmlReportPayload {
        generated_at_ms,
        playright_version: env!("CARGO_PKG_VERSION").to_string(),
        stats: HtmlReportStats {
            total: results.len(),
            passed,
            failed,
            flaky,
            skipped,
            interrupted,
            duration_ms: elapsed_ms,
            daemon_total_rss_mb: total_rss_mb,
        },
        projects: project_set.into_iter().collect(),
        metadata: metadata.clone(),
        tests,
    };

    let raw_json = serde_json::to_string(&payload)?;
    let safe_json = escape_json_for_script(&raw_json);
    Ok(REPORT_HTML_TEMPLATE.replace(REPORT_DATA_PLACEHOLDER, &safe_json))
}

/// Escapes serialized JSON so it can be embedded safely inside an HTML `<script>` element
/// without allowing `</script>`, HTML comments (`<!--`/`-->`), or JS line separators to break out.
pub(crate) fn escape_json_for_script(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for ch in json.chars() {
        match ch {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            _ => out.push(ch),
        }
    }
    out
}

fn copy_attachment_to_data(
    src_path: &str,
    label: &str,
    data_dir: &Path,
) -> Option<HtmlAttachment> {
    let src = Path::new(src_path);
    if !src.is_file() {
        return None;
    }
    let bytes = fs::read(src).ok()?;
    let digest = Sha256::digest(&bytes);
    let mut hash_hex = String::with_capacity(16);
    for b in digest.iter().take(8) {
        use std::fmt::Write as _;
        let _ = write!(&mut hash_hex, "{b:02x}");
    }
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|e| !e.is_empty() && e.len() <= 10 && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or_else(|| "bin".to_string());

    let dest_name = format!("{hash_hex}.{ext}");
    if fs::create_dir_all(data_dir).is_err() {
        return None;
    }
    let dest_path = data_dir.join(&dest_name);
    if !dest_path.exists() && fs::write(&dest_path, &bytes).is_err() {
        return None;
    }

    Some(HtmlAttachment {
        name: label.to_string(),
        content_type: mime_type_for_ext(&ext).to_string(),
        path: format!("data/{dest_name}"),
        size_bytes: bytes.len(),
    })
}

fn split_error_and_stack(clean: &str) -> (Option<String>, Option<String>) {
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    let mut msg_lines = Vec::new();
    let mut stack_lines = Vec::new();
    let mut in_stack = false;
    for line in trimmed.lines() {
        if !in_stack && line.trim_start().starts_with("at ") {
            in_stack = true;
        }
        if in_stack {
            stack_lines.push(line);
        } else {
            msg_lines.push(line);
        }
    }
    let message = if msg_lines.is_empty() {
        None
    } else {
        Some(msg_lines.join("\n"))
    };
    let stack = if stack_lines.is_empty() {
        None
    } else {
        Some(stack_lines.join("\n"))
    };
    (message, stack)
}

fn rel_posix_path(file: &str, base: &Path) -> String {
    let p = Path::new(file);
    p.strip_prefix(base)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/")
}

use crate::util::{strip_ansi, write_atomic};

// ---------------------------------------------------------------------------
// `playright show-report` local HTTP server
// ---------------------------------------------------------------------------

/// Resolves the report directory for `playright show-report`, validates `index.html`,
/// serves the directory over a local HTTP server, and opens it in the default browser
/// unless `--no-open` or a headless/CI environment is detected.
pub async fn run_show_report(opts: ShowReportOpts) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let report_dir = match opts.report_dir {
        Some(p) if p.is_absolute() => p,
        Some(p) => cwd.join(p),
        None => std::env::var("PLAYWRIGHT_HTML_REPORT")
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| {
                let p = PathBuf::from(s);
                if p.is_absolute() { p } else { cwd.join(p) }
            })
            .unwrap_or_else(|| cwd.join(DEFAULT_REPORT_DIR)),
    };

    if !report_dir.is_dir() || !report_dir.join("index.html").is_file() {
        bail!(
            "No HTML report found at {}. Run `playright test --reporter=html` first.",
            report_dir.display()
        );
    }

    let canon_root = Arc::new(fs::canonicalize(&report_dir).with_context(|| {
        format!(
            "failed to canonicalize report directory {}",
            report_dir.display()
        )
    })?);

    let listener = match TcpListener::bind((opts.host.as_str(), opts.port)).await {
        Ok(l) => l,
        Err(_) if opts.port != 0 => TcpListener::bind((opts.host.as_str(), 0))
            .await
            .with_context(|| {
                format!(
                    "failed to bind report server on {} (port {} or ephemeral)",
                    opts.host, opts.port
                )
            })?,
        Err(err) => {
            return Err(err).with_context(|| {
                format!("failed to bind report server on {}:{}", opts.host, opts.port)
            });
        }
    };

    let bound_port = listener.local_addr()?.port();
    let bind_url = format_host_url(&opts.host, bound_port);
    let open_url = browser_open_url(&opts.host, bound_port);

    if open_url != bind_url {
        println!("\n  Serving HTML report at {open_url} (listening on {bind_url}). Press Ctrl+C to quit.\n");
    } else {
        println!("\n  Serving HTML report at {bind_url}. Press Ctrl+C to quit.\n");
    }

    if !opts.no_open && !crate::headful::is_headless_or_ci() {
        open_in_os_browser(&open_url);
    }

    let conn_sem = Arc::new(Semaphore::new(REPORT_CONN_LIMIT));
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
                let root = Arc::clone(&canon_root);
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = tokio::time::timeout(
                        Duration::from_secs(15),
                        handle_report_http(stream, &root),
                    )
                    .await;
                });
            }
        }
    }
    Ok(())
}

async fn handle_report_http(mut stream: TcpStream, canon_root: &Path) -> anyhow::Result<()> {
    let (method, target) = match read_http_request_head(&mut stream, MAX_REQUEST_HEADER_BYTES).await?
    {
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
        ParsedRequestHead::Valid { method, target, .. } => (method, target),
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

    let Some(file_path) = resolve_safe_report_path(canon_root, &decoded) else {
        write_http_resp(
            &mut stream,
            "404 Not Found",
            "text/plain; charset=utf-8",
            &[],
            b"Not Found",
            is_head,
        )
        .await?;
        return Ok(());
    };

    let read_path = file_path.clone();
    let bytes = match tokio::task::spawn_blocking(move || std::fs::read(&read_path)).await {
        Ok(Ok(b)) => b,
        _ => {
            write_http_resp(
                &mut stream,
                "404 Not Found",
                "text/plain; charset=utf-8",
                &[],
                b"Not Found",
                is_head,
            )
            .await?;
            return Ok(());
        }
    };

    let content_type = mime_type_for_path(&file_path);
    let is_data_asset = file_path
        .strip_prefix(canon_root)
        .is_ok_and(|rel| rel.starts_with("data"));
    let extra_headers: &[(&str, &str)] = if is_data_asset {
        &[("Content-Security-Policy", "sandbox")]
    } else {
        &[]
    };
    write_http_resp(
        &mut stream,
        "200 OK",
        content_type,
        extra_headers,
        &bytes,
        is_head,
    )
    .await
}

/// Resolves a decoded URL path under `canon_root` while rejecting path traversal,
/// backslashes, null bytes, and symlinks pointing outside `canon_root`.
pub(crate) fn resolve_safe_report_path(canon_root: &Path, decoded_path: &str) -> Option<PathBuf> {
    if decoded_path.contains('\0') || decoded_path.contains('\\') {
        return None;
    }
    let trimmed = decoded_path.trim_start_matches('/');
    let rel_str = if trimmed.is_empty() {
        "index.html"
    } else {
        trimmed
    };

    let mut clean = PathBuf::new();
    for comp in Path::new(rel_str).components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if clean.as_os_str().is_empty() {
        clean.push("index.html");
    }

    let candidate = canon_root.join(clean);
    let canon_file = fs::canonicalize(&candidate).ok()?;
    if !canon_file.starts_with(canon_root) || !canon_file.is_file() {
        return None;
    }
    Some(canon_file)
}

pub(crate) fn mime_type_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    mime_type_for_ext(&ext)
}

fn mime_type_for_ext(ext: &str) -> &'static str {
    match ext {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "txt" | "log" | "md" => "text/plain; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        "zip" => "application/zip",
        "webm" => "video/webm",
        "mp4" => "video/mp4",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

// ---------------------------------------------------------------------------
// Self-contained HTML report template (zero external dependencies)
// ---------------------------------------------------------------------------

const REPORT_HTML_TEMPLATE: &str = include_str!(concat!(env!("OUT_DIR"), "/html_reporter.min.html"));

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_runner::{DiffPathsMeta, NearMatchMeta};

    fn sample_event(title: &str, status: &str, retry: usize) -> TestResultEvent {
        TestResultEvent {
            event_type: "test_result".to_string(),
            file: "/repo/e2e/auth.spec.ts".to_string(),
            line: 14,
            title: title.to_string(),
            title_path: vec!["auth".to_string(), title.to_string()],
            project_name: "chromium".to_string(),
            engine: "chromium".to_string(),
            status: status.to_string(),
            retry,
            duration_ms: 120,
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
    fn html_reporter_options_resolve_config_env_and_defaults() {
        let cfg_dir = Path::new("/proj/conf");
        let cwd = Path::new("/proj");
        let no_env = |_: &str| None;

        // Defaults
        let def = HtmlReporterOptions::resolve(None, cfg_dir, cwd, &no_env);
        assert_eq!(def.output_folder, Path::new("/proj/playwright-report"));
        assert_eq!(def.open, HtmlOpenMode::OnFailure);
        assert_eq!(def.host, "127.0.0.1");
        assert_eq!(def.port, 9323);

        // Env vars relative to cwd
        let env = |k: &str| match k {
            "PLAYWRIGHT_HTML_REPORT" => Some("env-report".to_string()),
            "PLAYWRIGHT_HTML_OPEN" => Some("always".to_string()),
            "PLAYWRIGHT_HTML_HOST" => Some("localhost".to_string()),
            "PLAYWRIGHT_HTML_PORT" => Some("9444".to_string()),
            _ => None,
        };
        let from_env = HtmlReporterOptions::resolve(None, cfg_dir, cwd, &env);
        assert_eq!(from_env.output_folder, Path::new("/proj/env-report"));
        assert_eq!(from_env.open, HtmlOpenMode::Always);
        assert_eq!(from_env.host, "localhost");
        assert_eq!(from_env.port, 9444);

        // Config options win over env vars, outputFolder resolved relative to config_dir
        let raw = serde_json::json!({
            "outputFolder": "custom-html",
            "open": "never",
            "host": "127.0.0.1",
            "port": 9555
        });
        let from_cfg = HtmlReporterOptions::resolve(Some(&raw), cfg_dir, cwd, &env);
        assert_eq!(from_cfg.output_folder, Path::new("/proj/conf/custom-html"));
        assert_eq!(from_cfg.open, HtmlOpenMode::Never);
        assert_eq!(from_cfg.host, "127.0.0.1");
        assert_eq!(from_cfg.port, 9555);
    }

    #[test]
    fn html_open_mode_respects_ci_and_failure_state() {
        assert!(HtmlOpenMode::Always.should_open(false, false));
        assert!(HtmlOpenMode::Always.should_open(true, false));
        assert!(!HtmlOpenMode::Always.should_open(true, true));

        assert!(!HtmlOpenMode::Never.should_open(false, false));
        assert!(!HtmlOpenMode::Never.should_open(true, false));
        assert!(!HtmlOpenMode::Never.should_open(true, true));

        assert!(!HtmlOpenMode::OnFailure.should_open(false, false));
        assert!(HtmlOpenMode::OnFailure.should_open(true, false));
        assert!(!HtmlOpenMode::OnFailure.should_open(true, true));
    }

    #[test]
    fn escape_json_for_script_prevents_script_breakout_and_xss() {
        let dangerous = r#"{"msg":"</script><img src=x onerror=alert(1)><!-- & -->\u2028"}"#;
        let raw = serde_json::to_string(&serde_json::json!({
            "msg": "</script><script>alert('xss')</script><!-- --> & \u{2028}\u{2029}",
            "raw": dangerous,
        }))
        .unwrap();

        let escaped = escape_json_for_script(&raw);
        assert!(!escaped.contains("</script"), "must not contain </script");
        assert!(!escaped.contains("<script"), "must not contain <script");
        assert!(!escaped.contains("<!--"), "must not contain <!--");
        assert!(!escaped.contains("-->"), "must not contain -->");
        assert!(!escaped.contains('<'));
        assert!(!escaped.contains('>'));
        assert!(!escaped.contains('&'));
        assert!(!escaped.contains('\u{2028}'));
        assert!(!escaped.contains('\u{2029}'));

        // Must remain valid JSON that round-trips identically when parsed.
        let parsed: serde_json::Value = serde_json::from_str(&escaped).unwrap();
        assert_eq!(
            parsed["msg"].as_str().unwrap(),
            "</script><script>alert('xss')</script><!-- --> & \u{2028}\u{2029}"
        );
    }

    #[test]
    fn build_and_write_html_report_embeds_data_escapes_xss_and_copies_attachments() {
        let tmp = std::env::temp_dir().join(format!(
            "playright-html-report-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let src_dir = tmp.join("artifacts");
        let report_dir = tmp.join("playwright-report");
        fs::create_dir_all(&src_dir).unwrap();

        let som_file = src_dir.join("failure-som.webp");
        let exp_file = src_dir.join("expected.png");
        let act_file = src_dir.join("actual.png");
        fs::write(&som_file, b"RIFF\x00\x00\x00\x00WEBP").unwrap();
        fs::write(&exp_file, b"\x89PNG\r\n\x1a\nexpected").unwrap();
        fs::write(&act_file, b"\x89PNG\r\n\x1a\nactual").unwrap();

        let passed = sample_event("logs in", "passed", 0);
        let flaky = sample_event("recovers on retry", "passed", 1);
        let skipped = sample_event("skipped case", "skipped", 0);
        let mut failed = sample_event("xss </script><script>alert(1)</script>", "failed", 0);
        failed.error_message = Some(
            "\x1b[31mBoom </script>\x1b[39m\n    at /repo/e2e/auth.spec.ts:22:5".to_string(),
        );
        failed.error_location = Some("/repo/e2e/auth.spec.ts:22:5".to_string());
        failed.locator = Some("getByRole('button', { name: '<Submit>' })".to_string());
        failed.near_matches = Some(vec![NearMatchMeta {
            ref_id: 3,
            role: "button".to_string(),
            name: "Sign in".to_string(),
            test_id: None,
            placeholder: None,
        }]);
        failed.failure_som_path = Some(som_file.to_string_lossy().to_string());
        failed.diff_paths = Some(DiffPathsMeta {
            expected: exp_file.to_string_lossy().to_string(),
            actual: act_file.to_string_lossy().to_string(),
            diff: None,
        });

        let mut meta = serde_json::Map::new();
        meta.insert("env".to_string(), serde_json::json!("ci"));

        let index_path = write_html_report(
            &report_dir,
            &[passed, flaky, skipped, failed],
            2_345,
            Some(42.5),
            Path::new("/repo"),
            &meta,
        )
        .unwrap();

        assert!(index_path.is_file());
        let html = fs::read_to_string(&index_path).unwrap();
        assert!(html.contains("<!doctype html>"));
        assert!(!html.contains(REPORT_DATA_PLACEHOLDER));

        // Extract embedded JSON payload and verify stats + escaping + attachments.
        let start_marker = r#"<script id="playright-report-data" type="application/json">"#;
        let start = html.find(start_marker).unwrap() + start_marker.len();
        let end = html[start..].find("</script>").unwrap() + start;
        let embedded = &html[start..end];
        assert!(!embedded.contains("</script"));
        assert!(!embedded.contains("<script"));

        let parsed: serde_json::Value = serde_json::from_str(embedded).unwrap();
        assert_eq!(parsed["stats"]["total"], 4);
        assert_eq!(parsed["stats"]["passed"], 1);
        assert_eq!(parsed["stats"]["flaky"], 1);
        assert_eq!(parsed["stats"]["skipped"], 1);
        assert_eq!(parsed["stats"]["failed"], 1);

        let failed_json = &parsed["tests"][3];
        assert_eq!(failed_json["status"], "failed");
        assert_eq!(failed_json["errorMessage"], "Boom </script>");
        assert_eq!(failed_json["errorStack"], "    at /repo/e2e/auth.spec.ts:22:5");
        let atts = failed_json["attachments"].as_array().unwrap();
        assert_eq!(atts.len(), 3);
        for att in atts {
            let rel = att["path"].as_str().unwrap();
            assert!(rel.starts_with("data/"));
            assert!(report_dir.join(rel).is_file());
        }

        // Re-writing with no attachments prunes stale files from `data/`.
        let stale_path = report_dir.join(atts[0]["path"].as_str().unwrap());
        assert!(stale_path.is_file());
        write_html_report(
            &report_dir,
            &[sample_event("clean pass", "passed", 0)],
            100,
            None,
            Path::new("/repo"),
            &meta,
        )
        .unwrap();
        assert!(!stale_path.exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_safe_report_path_blocks_traversal_and_serves_valid_files() {
        let tmp = std::env::temp_dir().join(format!(
            "playright-show-report-sec-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let report_dir = tmp.join("report");
        let data_dir = report_dir.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(report_dir.join("index.html"), b"<h1>ok</h1>").unwrap();
        fs::write(data_dir.join("snap.webp"), b"webp").unwrap();
        fs::write(tmp.join("secret.txt"), b"secret").unwrap();

        let canon_root = fs::canonicalize(&report_dir).unwrap();
        assert_eq!(
            resolve_safe_report_path(&canon_root, "/"),
            Some(fs::canonicalize(report_dir.join("index.html")).unwrap())
        );
        assert_eq!(
            resolve_safe_report_path(&canon_root, "/data/snap.webp"),
            Some(fs::canonicalize(data_dir.join("snap.webp")).unwrap())
        );
        assert_eq!(resolve_safe_report_path(&canon_root, "/../secret.txt"), None);
        assert_eq!(resolve_safe_report_path(&canon_root, "/data/../../secret.txt"), None);
        assert_eq!(resolve_safe_report_path(&canon_root, "/data\\snap.webp"), None);
        assert_eq!(resolve_safe_report_path(&canon_root, "/index.html\0.png"), None);

        assert_eq!(mime_type_for_path(Path::new("index.html")), "text/html; charset=utf-8");
        assert_eq!(mime_type_for_path(Path::new("snap.webp")), "image/webp");
        assert_eq!(mime_type_for_path(Path::new("trace.zip")), "application/zip");
        assert_eq!(mime_type_for_path(Path::new("unknown.xyz")), "application/octet-stream");

        assert_eq!(browser_open_url("0.0.0.0", 9323), "http://localhost:9323");
        assert_eq!(browser_open_url("::", 9323), "http://localhost:9323");
        assert_eq!(browser_open_url("[::]", 9323), "http://localhost:9323");
        assert_eq!(browser_open_url("127.0.0.1", 9323), "http://127.0.0.1:9323");
        assert_eq!(browser_open_url("::1", 9323), "http://[::1]:9323");

        let _ = fs::remove_dir_all(&tmp);
    }
}
