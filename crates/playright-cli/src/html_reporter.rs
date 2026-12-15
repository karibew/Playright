//! Self-contained Playwright-compatible `html` reporter and `show-report` HTTP server (#67).

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::test_runner::TestResultEvent;

pub(crate) const DEFAULT_REPORT_DIR: &str = "playwright-report";
pub(crate) const DEFAULT_SHOW_REPORT_HOST: &str = "127.0.0.1";
pub(crate) const DEFAULT_SHOW_REPORT_PORT: u16 = 9323;

const REPORT_CONN_LIMIT: usize = 64;
const MAX_REQUEST_HEADER_BYTES: usize = 32 * 1024;
const REPORT_DATA_PLACEHOLDER: &str = "__PLAYRIGHT_REPORT_JSON__";

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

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

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("index.html");
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".playright-{}-{seq}-{file_name}.tmp",
        std::process::id()
    ));
    let mut f = fs::File::create(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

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

    if !opts.no_open && !is_headless_or_ci() {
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

async fn handle_report_http(mut stream: TcpStream, canon_root: &Path) -> anyhow::Result<()> {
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

    let bytes = match tokio::fs::read(&file_path).await {
        Ok(b) => b,
        Err(_) => {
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
    String::from_utf8_lossy(&out).to_string()
}

// ---------------------------------------------------------------------------
// Self-contained HTML report template (zero external dependencies)
// ---------------------------------------------------------------------------

const REPORT_HTML_TEMPLATE: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>PlayRight Test Report</title>
<style>
  :root {
    --bg: #0b101b;
    --surface: #111827;
    --surface2: #172033;
    --border: #243047;
    --text: #f3f6fc;
    --muted: #94a3b8;
    --pass: #10b981;
    --pass-bg: rgba(16, 185, 129, 0.14);
    --fail: #ef4444;
    --fail-bg: rgba(239, 68, 68, 0.14);
    --flaky: #f59e0b;
    --flaky-bg: rgba(245, 158, 11, 0.15);
    --skip: #94a3b8;
    --skip-bg: rgba(148, 163, 184, 0.14);
    --accent: #3b82f6;
    --code-bg: #070b14;
  }
  :root[data-theme="light"] {
    --bg: #f6f8fb;
    --surface: #ffffff;
    --surface2: #f1f5f9;
    --border: #dbe3ee;
    --text: #0f172a;
    --muted: #64748b;
    --pass: #059669;
    --pass-bg: rgba(5, 150, 105, 0.12);
    --fail: #dc2626;
    --fail-bg: rgba(220, 38, 38, 0.10);
    --flaky: #d97706;
    --flaky-bg: rgba(217, 119, 6, 0.12);
    --skip: #64748b;
    --skip-bg: rgba(100, 116, 139, 0.12);
    --accent: #2563eb;
    --code-bg: #f8fafc;
  }
  * { box-sizing: border-box; }
  body {
    margin: 0;
    background: var(--bg);
    color: var(--text);
    font-family: ui-sans-serif, -apple-system, BlinkMacSystemFont, "Segoe UI", Inter, Roboto, sans-serif;
    font-size: 14px;
    line-height: 1.5;
  }
  code, pre, .mono {
    font-family: ui-monospace, "SF Mono", Menlo, Consolas, monospace;
  }
  header {
    position: sticky;
    top: 0;
    z-index: 20;
    background: var(--surface);
    border-bottom: 1px solid var(--border);
    padding: 14px 24px;
  }
  .header-top {
    max-width: 1280px;
    margin: 0 auto;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
  }
  .brand {
    display: flex;
    align-items: center;
    gap: 10px;
    font-weight: 800;
    font-size: 18px;
    letter-spacing: -0.02em;
  }
  .brand-mark {
    width: 10px;
    height: 10px;
    border-radius: 999px;
    background: var(--pass);
  }
  .brand-mark.has-fail { background: var(--fail); }
  .meta-bar {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 12px;
    color: var(--muted);
    font-size: 12.5px;
  }
  .container {
    max-width: 1280px;
    margin: 0 auto;
    padding: 20px 24px 64px;
  }
  .summary-row {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    margin-bottom: 16px;
  }
  .stat-pill {
    display: inline-flex;
    align-items: center;
    gap: 7px;
    padding: 7px 13px;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: var(--surface);
    color: var(--text);
    font-size: 13px;
    font-weight: 600;
    cursor: pointer;
    transition: border-color 0.15s, background 0.15s;
  }
  .stat-pill:hover { border-color: var(--accent); }
  .stat-pill.active {
    border-color: var(--accent);
    box-shadow: 0 0 0 1px var(--accent);
  }
  .stat-pill .count {
    padding: 1px 7px;
    border-radius: 999px;
    font-size: 12px;
    background: var(--surface2);
  }
  .stat-pill.st-passed .count { color: var(--pass); background: var(--pass-bg); }
  .stat-pill.st-failed .count { color: var(--fail); background: var(--fail-bg); }
  .stat-pill.st-flaky .count { color: var(--flaky); background: var(--flaky-bg); }
  .stat-pill.st-skipped .count { color: var(--skip); background: var(--skip-bg); }
  .stat-pill.st-interrupted .count { color: var(--fail); background: var(--fail-bg); }

  .toolbar {
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
    align-items: center;
    margin-bottom: 18px;
    padding: 12px 14px;
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 12px;
  }
  .search-input {
    flex: 1;
    min-width: 220px;
    padding: 8px 12px;
    border-radius: 8px;
    border: 1px solid var(--border);
    background: var(--bg);
    color: var(--text);
    font: inherit;
    font-size: 13.5px;
  }
  .search-input:focus {
    outline: none;
    border-color: var(--accent);
  }
  select, .btn {
    padding: 7px 12px;
    border-radius: 8px;
    border: 1px solid var(--border);
    background: var(--surface2);
    color: var(--text);
    font: inherit;
    font-size: 13px;
    cursor: pointer;
  }
  .btn:hover, select:hover { border-color: var(--accent); }

  .file-group {
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 12px;
    margin-bottom: 14px;
    overflow: hidden;
  }
  .file-header {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 10px 16px;
    background: var(--surface2);
    border-bottom: 1px solid var(--border);
    font-weight: 600;
    font-size: 13px;
  }
  .file-meta {
    display: flex;
    align-items: center;
    gap: 10px;
    color: var(--muted);
    font-weight: 500;
    font-size: 12px;
  }
  .test-item {
    border-bottom: 1px solid var(--border);
  }
  .test-item:last-child { border-bottom: none; }
  .test-row {
    width: 100%;
    text-align: left;
    background: transparent;
    border: none;
    color: var(--text);
    padding: 10px 16px;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    cursor: pointer;
    font: inherit;
  }
  .test-row:hover { background: rgba(148, 163, 184, 0.06); }
  .test-left {
    display: flex;
    align-items: center;
    gap: 10px;
    min-width: 0;
    flex: 1;
  }
  .status-icon {
    flex-shrink: 0;
    width: 22px;
    height: 22px;
    border-radius: 6px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    font-size: 12px;
    font-weight: 800;
  }
  .icon-passed { color: var(--pass); background: var(--pass-bg); }
  .icon-failed, .icon-interrupted { color: var(--fail); background: var(--fail-bg); }
  .icon-flaky { color: var(--flaky); background: var(--flaky-bg); }
  .icon-skipped { color: var(--skip); background: var(--skip-bg); }
  .test-title {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .test-right {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-shrink: 0;
    font-size: 12px;
    color: var(--muted);
  }
  .badge {
    padding: 2px 7px;
    border-radius: 6px;
    border: 1px solid var(--border);
    background: var(--surface2);
    color: var(--muted);
    font-size: 11.5px;
    font-weight: 600;
  }
  .badge-retry { color: var(--flaky); border-color: rgba(245, 158, 11, 0.4); background: var(--flaky-bg); }
  .badge-diag { color: var(--accent); border-color: rgba(56, 189, 248, 0.4); background: rgba(56, 189, 248, 0.1); }
  .diag-card {
    padding: 10px 12px;
    border-radius: 8px;
    border: 1px solid rgba(56, 189, 248, 0.35);
    background: var(--surface);
    font-size: 12.5px;
  }
  .diag-header {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 8px;
    margin-bottom: 6px;
  }
  .diag-summary { font-weight: 600; color: var(--text); }
  .diag-evidence {
    margin: 6px 0 6px 18px;
    padding: 0;
    color: var(--muted);
    font-size: 12px;
  }
  .diag-evidence li { margin-bottom: 2px; }
  .diag-suggestion {
    color: var(--text);
    font-size: 12px;
    margin-top: 4px;
  }
  .test-details {
    padding: 12px 16px 16px 48px;
    border-top: 1px dashed var(--border);
    background: var(--code-bg);
    display: none;
  }
  .test-item.expanded .test-details { display: block; }
  .detail-section { margin-bottom: 12px; }
  .detail-section:last-child { margin-bottom: 0; }
  .detail-label {
    font-size: 11px;
    text-transform: uppercase;
    letter-spacing: 0.06em;
    color: var(--muted);
    font-weight: 700;
    margin-bottom: 5px;
  }
  .code-block {
    margin: 0;
    padding: 10px 12px;
    border-radius: 8px;
    border: 1px solid var(--border);
    background: var(--surface);
    color: var(--text);
    font-size: 12.5px;
    white-space: pre-wrap;
    word-break: break-word;
    overflow-x: auto;
  }
  .code-block.err-block {
    border-color: rgba(239, 68, 68, 0.45);
    color: var(--fail);
  }
  .kv-grid {
    display: grid;
    grid-template-columns: auto 1fr;
    gap: 4px 12px;
    font-size: 12.5px;
  }
  .kv-key { color: var(--muted); font-weight: 600; }
  .attachments-grid {
    display: flex;
    flex-wrap: wrap;
    gap: 12px;
  }
  .att-card {
    border: 1px solid var(--border);
    border-radius: 10px;
    background: var(--surface);
    overflow: hidden;
    max-width: 320px;
  }
  .att-card img {
    display: block;
    max-width: 320px;
    max-height: 200px;
    object-fit: contain;
    background: #000;
    cursor: zoom-in;
  }
  .att-info {
    padding: 7px 10px;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    font-size: 12px;
  }
  .att-info a {
    color: var(--accent);
    text-decoration: none;
    font-weight: 600;
  }
  .att-info a:hover { text-decoration: underline; }
  .empty-state {
    text-align: center;
    padding: 48px 16px;
    color: var(--muted);
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 12px;
  }
  .metadata-card {
    margin-top: 24px;
    padding: 14px 16px;
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 12px;
  }
  .lightbox {
    position: fixed;
    inset: 0;
    background: rgba(0, 0, 0, 0.85);
    display: none;
    align-items: center;
    justify-content: center;
    z-index: 50;
    padding: 24px;
    cursor: zoom-out;
  }
  .lightbox.open { display: flex; }
  .lightbox img {
    max-width: 95vw;
    max-height: 92vh;
    border-radius: 8px;
    box-shadow: 0 20px 50px rgba(0, 0, 0, 0.6);
  }
</style>
</head>
<body>
<header>
  <div class="header-top">
    <div class="brand">
      <span class="brand-mark" id="brand-mark"></span>
      <span>PlayRight</span>
      <span class="mono" style="font-size:12px;font-weight:500;color:var(--muted)">HTML Report</span>
    </div>
    <div class="meta-bar" id="meta-bar">
      <button class="btn" id="theme-toggle" type="button">Light theme</button>
    </div>
  </div>
</header>
<main class="container">
  <div class="summary-row" id="summary-row"></div>
  <div class="toolbar">
    <input id="search-box" class="search-input" type="search" placeholder="Filter tests by title, file, project, or error..." />
    <select id="project-filter" aria-label="Filter by project">
      <option value="">All projects</option>
    </select>
    <button class="btn" id="expand-all" type="button">Expand all</button>
    <button class="btn" id="collapse-all" type="button">Collapse all</button>
  </div>
  <div id="report-list"></div>
  <div id="metadata-container"></div>
</main>
<div class="lightbox" id="lightbox"><img id="lightbox-img" alt="Attachment preview" /></div>

<script id="playright-report-data" type="application/json">__PLAYRIGHT_REPORT_JSON__</script>
<script>
(function () {
  const dataEl = document.getElementById('playright-report-data');
  const report = JSON.parse(dataEl.textContent || '{}');
  const stats = report.stats || {};
  const allTests = Array.isArray(report.tests) ? report.tests : [];
  const state = { status: 'all', project: '', query: '', expanded: new Set() };

  // Auto-expand failures when there are a manageable number of them.
  const failedTests = allTests.filter((t) => t.status === 'failed' || t.status === 'interrupted');
  if (failedTests.length > 0 && failedTests.length <= 10) {
    failedTests.forEach((t) => state.expanded.add(t.id));
  }

  function fmtDuration(ms) {
    if (ms < 1000) return ms + 'ms';
    if (ms < 60000) return (ms / 1000).toFixed(1) + 's';
    return (ms / 60000).toFixed(1) + 'm';
  }

  function fmtBytes(n) {
    if (n < 1024) return n + ' B';
    if (n < 1024 * 1024) return (n / 1024).toFixed(1) + ' KB';
    return (n / (1024 * 1024)).toFixed(1) + ' MB';
  }

  function safeAttachmentPath(p) {
    return typeof p === 'string' && p.startsWith('data/') && !p.includes('..') && !p.includes('\\');
  }

  function el(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  // Header metadata
  const brandMark = document.getElementById('brand-mark');
  if ((stats.failed || 0) > 0 || (stats.interrupted || 0) > 0) {
    brandMark.classList.add('has-fail');
  }
  const metaBar = document.getElementById('meta-bar');
  const themeToggle = document.getElementById('theme-toggle');
  const metaItems = [];
  if (typeof stats.durationMs === 'number') metaItems.push('Duration: ' + fmtDuration(stats.durationMs));
  if (typeof stats.daemonTotalRssMb === 'number') metaItems.push('playrightd RAM: ' + stats.daemonTotalRssMb.toFixed(1) + ' MB');
  if (report.generatedAtMs) metaItems.push(new Date(report.generatedAtMs).toLocaleString());
  if (report.playrightVersion) metaItems.push('v' + report.playrightVersion);
  metaItems.forEach((txt) => {
    metaBar.insertBefore(el('span', 'mono', txt), themeToggle);
  });

  themeToggle.addEventListener('click', () => {
    const root = document.documentElement;
    const isLight = root.getAttribute('data-theme') === 'light';
    if (isLight) {
      root.removeAttribute('data-theme');
      themeToggle.textContent = 'Light theme';
    } else {
      root.setAttribute('data-theme', 'light');
      themeToggle.textContent = 'Dark theme';
    }
  });

  // Project filter dropdown
  const projectSelect = document.getElementById('project-filter');
  const projects = Array.isArray(report.projects) ? report.projects : [];
  if (projects.length === 0) {
    projectSelect.style.display = 'none';
  } else {
    projects.forEach((p) => {
      const opt = el('option', '', p);
      opt.value = p;
      projectSelect.appendChild(opt);
    });
  }

  // Summary pills
  const summaryRow = document.getElementById('summary-row');
  const pills = [
    { key: 'all', label: 'All', count: stats.total || 0 },
    { key: 'passed', label: 'Passed', count: stats.passed || 0 },
    { key: 'failed', label: 'Failed', count: stats.failed || 0 },
    { key: 'flaky', label: 'Flaky', count: stats.flaky || 0 },
    { key: 'skipped', label: 'Skipped', count: stats.skipped || 0 },
  ];
  if ((stats.interrupted || 0) > 0) {
    pills.push({ key: 'interrupted', label: 'Interrupted', count: stats.interrupted });
  }

  function renderSummary() {
    summaryRow.textContent = '';
    pills.forEach((p) => {
      const btn = el('button', 'stat-pill st-' + p.key + (state.status === p.key ? ' active' : ''));
      btn.type = 'button';
      btn.appendChild(el('span', '', p.label));
      btn.appendChild(el('span', 'count mono', p.count));
      btn.addEventListener('click', () => {
        state.status = p.key;
        renderSummary();
        renderList();
      });
      summaryRow.appendChild(btn);
    });
  }

  function statusSymbol(st) {
    if (st === 'passed') return '✓';
    if (st === 'flaky') return '⚠';
    if (st === 'skipped') return '−';
    if (st === 'interrupted') return '!';
    return '✘';
  }

  function filteredTests() {
    const q = state.query.trim().toLowerCase();
    return allTests.filter((t) => {
      if (state.status !== 'all' && t.status !== state.status) return false;
      if (state.project && t.projectName !== state.project) return false;
      if (q) {
        const hay = [
          t.file,
          (t.titlePath || []).join(' '),
          t.projectName,
          t.errorMessage || '',
          t.errorLocation || '',
          t.diagnosis ? (t.diagnosis.category + ' ' + (t.diagnosis.summary || '')) : '',
        ].join(' ').toLowerCase();
        if (!hay.includes(q)) return false;
      }
      return true;
    });
  }

  const lightbox = document.getElementById('lightbox');
  const lightboxImg = document.getElementById('lightbox-img');
  lightbox.addEventListener('click', () => lightbox.classList.remove('open'));
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape') lightbox.classList.remove('open');
  });

  function renderDetails(t) {
    const wrap = el('div', 'test-details');

    const metaGrid = el('div', 'detail-section kv-grid');
    const addKv = (k, v) => {
      if (!v) return;
      metaGrid.appendChild(el('div', 'kv-key', k));
      metaGrid.appendChild(el('div', 'mono', v));
    };
    addKv('Location', t.errorLocation || (t.line > 0 ? t.file + ':' + t.line : t.file));
    if (t.projectName) addKv('Project', t.projectName);
    if (t.engine) addKv('Engine', t.engine);
    if (t.retry > 0) addKv('Retries', String(t.retry));
    if (t.repeatEachIndex > 0) addKv('Repeat', '#' + t.repeatEachIndex);
    if (t.locator) addKv('Locator', t.locator);
    if (t.expected) addKv('Expected', t.expected);
    if (t.actual) addKv('Received', t.actual);
    if (metaGrid.childNodes.length > 0) wrap.appendChild(metaGrid);

    if (t.diagnosis) {
      const sec = el('div', 'detail-section');
      sec.appendChild(el('div', 'detail-label', 'Flake Diagnosis'));
      const card = el('div', 'diag-card');
      const hdr = el('div', 'diag-header');
      const pct = Math.round(Math.max(0, Math.min(1, Number(t.diagnosis.confidence) || 0)) * 100);
      hdr.appendChild(el('span', 'badge badge-diag mono', t.diagnosis.category + ' · ' + pct + '%'));
      if (t.diagnosis.summary) {
        hdr.appendChild(el('span', 'diag-summary', t.diagnosis.summary));
      }
      card.appendChild(hdr);
      if (Array.isArray(t.diagnosis.evidence) && t.diagnosis.evidence.length > 0) {
        const ul = el('ul', 'diag-evidence mono');
        t.diagnosis.evidence.forEach((item) => {
          ul.appendChild(el('li', '', item));
        });
        card.appendChild(ul);
      }
      if (t.diagnosis.suggestion) {
        card.appendChild(el('div', 'diag-suggestion', 'Suggestion: ' + t.diagnosis.suggestion));
      }
      sec.appendChild(card);
      wrap.appendChild(sec);
    }

    if (t.errorMessage) {
      const sec = el('div', 'detail-section');
      sec.appendChild(el('div', 'detail-label', 'Error'));
      sec.appendChild(el('pre', 'code-block err-block', t.errorMessage));
      wrap.appendChild(sec);
    }

    if (t.errorStack) {
      const sec = el('div', 'detail-section');
      sec.appendChild(el('div', 'detail-label', 'Stack Trace'));
      sec.appendChild(el('pre', 'code-block', t.errorStack));
      wrap.appendChild(sec);
    }

    if (Array.isArray(t.nearMatches) && t.nearMatches.length > 0) {
      const sec = el('div', 'detail-section');
      sec.appendChild(el('div', 'detail-label', 'Near Matches'));
      const lines = t.nearMatches.map((m, i) => (i + 1) + '. [role=' + m.role + '] ' + JSON.stringify(m.name));
      sec.appendChild(el('pre', 'code-block', lines.join('\n')));
      wrap.appendChild(sec);
    }

    if (Array.isArray(t.stdout) && t.stdout.length > 0) {
      const sec = el('div', 'detail-section');
      sec.appendChild(el('div', 'detail-label', 'Stdout'));
      sec.appendChild(el('pre', 'code-block', t.stdout.join('\n')));
      wrap.appendChild(sec);
    }

    if (Array.isArray(t.stderr) && t.stderr.length > 0) {
      const sec = el('div', 'detail-section');
      sec.appendChild(el('div', 'detail-label', 'Stderr'));
      sec.appendChild(el('pre', 'code-block err-block', t.stderr.join('\n')));
      wrap.appendChild(sec);
    }

    if (Array.isArray(t.telemetry) && t.telemetry.length > 0) {
      const sec = el('div', 'detail-section');
      sec.appendChild(el('div', 'detail-label', 'Telemetry (' + t.telemetry.length + ')'));
      const lines = t.telemetry.map((ev) => '[' + ev.kind + '] ' + ev.text);
      sec.appendChild(el('pre', 'code-block', lines.join('\n')));
      wrap.appendChild(sec);
    }

    if (Array.isArray(t.attachments) && t.attachments.length > 0) {
      const sec = el('div', 'detail-section');
      sec.appendChild(el('div', 'detail-label', 'Attachments'));
      const grid = el('div', 'attachments-grid');
      t.attachments.forEach((att) => {
        if (!safeAttachmentPath(att.path)) return;
        const card = el('div', 'att-card');
        if (att.contentType && att.contentType.startsWith('image/')) {
          const img = document.createElement('img');
          img.src = att.path;
          img.alt = att.name;
          img.loading = 'lazy';
          img.addEventListener('click', () => {
            lightboxImg.src = att.path;
            lightbox.classList.add('open');
          });
          card.appendChild(img);
        } else if (att.contentType && att.contentType.startsWith('video/')) {
          const vid = document.createElement('video');
          vid.src = att.path;
          vid.controls = true;
          vid.preload = 'metadata';
          vid.style.width = '100%';
          vid.style.maxHeight = '240px';
          vid.style.background = '#000';
          card.appendChild(vid);
        }
        const info = el('div', 'att-info');
        const link = el('a', '', att.name);
        link.href = att.path;
        link.target = '_blank';
        link.rel = 'noopener noreferrer';
        info.appendChild(link);
        info.appendChild(el('span', 'mono', fmtBytes(att.sizeBytes || 0)));
        card.appendChild(info);
        grid.appendChild(card);
      });
      if (grid.childNodes.length > 0) {
        sec.appendChild(grid);
        wrap.appendChild(sec);
      }
    }

    return wrap;
  }

  const reportList = document.getElementById('report-list');
  function renderList() {
    reportList.textContent = '';
    const list = filteredTests();
    if (list.length === 0) {
      reportList.appendChild(el('div', 'empty-state', allTests.length === 0 ? 'No tests recorded in this report.' : 'No tests match the current filter.'));
      return;
    }

    // Group by file preserving first-seen order.
    const groups = new Map();
    list.forEach((t) => {
      const key = t.file || '(unknown file)';
      if (!groups.has(key)) groups.set(key, []);
      groups.get(key).push(t);
    });

    groups.forEach((tests, file) => {
      const groupEl = el('section', 'file-group');
      const header = el('div', 'file-header');
      header.appendChild(el('span', 'mono', file));

      const totalMs = tests.reduce((acc, t) => acc + (t.durationMs || 0), 0);
      const failCnt = tests.filter((t) => t.status === 'failed' || t.status === 'interrupted').length;
      const meta = el('div', 'file-meta mono');
      meta.appendChild(el('span', '', tests.length + (tests.length === 1 ? ' test' : ' tests')));
      if (failCnt > 0) {
        const failSpan = el('span', '', failCnt + ' failed');
        failSpan.style.color = 'var(--fail)';
        meta.appendChild(failSpan);
      }
      meta.appendChild(el('span', '', fmtDuration(totalMs)));
      header.appendChild(meta);
      groupEl.appendChild(header);

      tests.forEach((t) => {
        const item = el('div', 'test-item' + (state.expanded.has(t.id) ? ' expanded' : ''));
        const row = el('button', 'test-row');
        row.type = 'button';

        const left = el('div', 'test-left');
        left.appendChild(el('span', 'status-icon icon-' + t.status, statusSymbol(t.status)));
        const titleStr = (t.titlePath && t.titlePath.length ? t.titlePath.join(' › ') : t.title)
          + (t.repeatEachIndex > 0 ? ' (repeat #' + t.repeatEachIndex + ')' : '');
        left.appendChild(el('span', 'test-title', titleStr));
        row.appendChild(left);

        const right = el('div', 'test-right mono');
        if (t.diagnosis && t.diagnosis.category) {
          right.appendChild(el('span', 'badge badge-diag', t.diagnosis.category));
        }
        if (t.retry > 0) {
          right.appendChild(el('span', 'badge badge-retry', 'retry #' + t.retry));
        }
        if (t.projectName) {
          right.appendChild(el('span', 'badge', t.projectName));
        }
        if (t.line > 0) {
          right.appendChild(el('span', '', ':' + t.line));
        }
        right.appendChild(el('span', '', t.status === 'skipped' ? '—' : fmtDuration(t.durationMs || 0)));
        row.appendChild(right);

        row.addEventListener('click', () => {
          if (state.expanded.has(t.id)) {
            state.expanded.delete(t.id);
            item.classList.remove('expanded');
          } else {
            state.expanded.add(t.id);
            item.classList.add('expanded');
          }
        });

        item.appendChild(row);
        item.appendChild(renderDetails(t));
        groupEl.appendChild(item);
      });

      reportList.appendChild(groupEl);
    });
  }

  // Metadata card
  const metaContainer = document.getElementById('metadata-container');
  const metadata = report.metadata && typeof report.metadata === 'object' ? report.metadata : {};
  const metaKeys = Object.keys(metadata);
  if (metaKeys.length > 0) {
    const card = el('section', 'metadata-card');
    card.appendChild(el('div', 'detail-label', 'Run Metadata'));
    card.appendChild(el('pre', 'code-block', JSON.stringify(metadata, null, 2)));
    metaContainer.appendChild(card);
  }

  document.getElementById('search-box').addEventListener('input', (e) => {
    state.query = e.target.value || '';
    renderList();
  });
  projectSelect.addEventListener('change', (e) => {
    state.project = e.target.value || '';
    renderList();
  });
  document.getElementById('expand-all').addEventListener('click', () => {
    filteredTests().forEach((t) => state.expanded.add(t.id));
    renderList();
  });
  document.getElementById('collapse-all').addEventListener('click', () => {
    state.expanded.clear();
    renderList();
  });

  renderSummary();
  renderList();
})();
</script>
</body>
</html>
"##;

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
