//! Autonomous Exploratory Bug Hunter (`playright explore <url>`).
//!
//! Performs a same-origin BFS crawl on the warm `playrightd` daemon, detecting
//! console errors, HTTP >= 400 / failed network requests, broken images,
//! horizontal overflow, and accessibility basics, then writes a structured JSON +
//! self-contained HTML report and optionally emits a deterministic `@crewkit/playright`
//! smoke `.spec.ts` suite.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TMP_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

use anyhow::{Context, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};
use playright_daemon::config::RuntimePaths;
use playright_protocol::{
    Command, EngineKind, EvalOpts, OpenOpts, ResponsePayload, ResponseStatus, SnapOpts,
    TelemetryEventKind,
};
use serde::{Deserialize, Serialize};

use crate::client::send_command;

pub struct ExploreOpts {
    pub url: String,
    pub as_profile: Option<String>,
    pub engine: Option<EngineKind>,
    pub max_pages: usize,
    pub max_depth: usize,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub allow_destructive: bool,
    pub fail_on_bugs: bool,
    pub emit_tests: Option<PathBuf>,
    pub out_dir: Option<PathBuf>,
    pub audit: Option<String>,
    pub engines: Option<String>,
    pub capture_bugs: bool,
    pub timeout_ms: Option<u64>,
    pub json: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExploreAuditGates {
    pub a11y: bool,
    pub perf: bool,
    pub security: bool,
}

impl ExploreAuditGates {
    pub fn any(self) -> bool {
        self.a11y || self.perf || self.security
    }
}

/// Parse and validate `--audit <gates>` for `playright explore`.
pub fn parse_explore_audit_gates(raw: &str) -> Result<ExploreAuditGates> {
    let mut gates = ExploreAuditGates::default();
    let mut saw_any = false;
    for tok in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        saw_any = true;
        match tok.to_ascii_lowercase().as_str() {
            "all" => {
                gates.a11y = true;
                gates.perf = true;
                gates.security = true;
            }
            "a11y" | "accessibility" => gates.a11y = true,
            "perf" | "performance" => gates.perf = true,
            "security" | "sec" => gates.security = true,
            other => {
                anyhow::bail!(
                    "Unknown --audit gate `{other}`. Valid gates: a11y, perf, security, all"
                );
            }
        }
    }
    if !saw_any {
        anyhow::bail!("empty --audit gate list; valid gates: a11y, perf, security, all");
    }
    Ok(gates)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedExploreEngines {
    pub engines: Vec<EngineKind>,
    pub warnings: Vec<String>,
}

fn engine_kind_label(e: EngineKind) -> &'static str {
    match e {
        EngineKind::Chromium => "chromium",
        EngineKind::WebKit => "webkit",
        EngineKind::IosSafari => "ios-safari",
    }
}

/// Parse `--engines <list>` (with graceful non-macOS WebKit/iOS skip).
pub fn parse_explore_engines(
    raw: Option<&str>,
    single_engine: Option<EngineKind>,
    is_macos: bool,
) -> Result<ParsedExploreEngines> {
    let mut requested: Vec<EngineKind> = Vec::new();
    match raw {
        Some(spec) => {
            if single_engine.is_some() {
                anyhow::bail!("cannot combine `--engine` with `--engines`; pass all desired engines via `--engines`");
            }
            for tok in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                match tok.to_ascii_lowercase().as_str() {
                    "chromium" | "chrome" => {
                        if !requested.contains(&EngineKind::Chromium) {
                            requested.push(EngineKind::Chromium);
                        }
                    }
                    "webkit" | "safari" => {
                        if !requested.contains(&EngineKind::WebKit) {
                            requested.push(EngineKind::WebKit);
                        }
                    }
                    "ios-safari" | "ios" => {
                        if !requested.contains(&EngineKind::IosSafari) {
                            requested.push(EngineKind::IosSafari);
                        }
                    }
                    "both" => {
                        if !requested.contains(&EngineKind::Chromium) {
                            requested.push(EngineKind::Chromium);
                        }
                        if !requested.contains(&EngineKind::WebKit) {
                            requested.push(EngineKind::WebKit);
                        }
                    }
                    other => {
                        anyhow::bail!(
                            "Unknown --engines value `{other}`. Valid engines: chromium, webkit, ios-safari, both"
                        );
                    }
                }
            }
            if requested.is_empty() {
                anyhow::bail!("empty --engines list; valid engines: chromium, webkit, ios-safari, both");
            }
        }
        None => {
            requested.push(single_engine.unwrap_or(EngineKind::Chromium));
        }
    }

    let mut engines = Vec::new();
    let mut warnings = Vec::new();
    for eng in requested {
        if !is_macos && matches!(eng, EngineKind::WebKit | EngineKind::IosSafari) {
            warnings.push(format!(
                "[playright] explore: skipping {} on {} (requires macOS)",
                engine_kind_label(eng),
                std::env::consts::OS
            ));
            continue;
        }
        engines.push(eng);
    }
    if engines.is_empty() {
        anyhow::bail!(
            "--engines produced 0 runnable engines on {} (webkit/ios-safari require macOS)",
            std::env::consts::OS
        );
    }
    Ok(ParsedExploreEngines { engines, warnings })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ExploreBugKind {
    ConsoleError,
    NetworkError,
    BrokenImage,
    HorizontalOverflow,
    Accessibility,
    Performance,
    Security,
    VisualDrift,
    NavigationError,
    ProbeError,
}

impl ExploreBugKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ConsoleError => "console-error",
            Self::NetworkError => "network-error",
            Self::BrokenImage => "broken-image",
            Self::HorizontalOverflow => "horizontal-overflow",
            Self::Accessibility => "accessibility",
            Self::Performance => "performance",
            Self::Security => "security",
            Self::VisualDrift => "visual-drift",
            Self::NavigationError => "navigation-error",
            Self::ProbeError => "probe-error",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExploreBug {
    pub kind: ExploreBugKind,
    pub severity: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExploredPage {
    pub url: String,
    pub depth: usize,
    pub title: String,
    pub links_discovered: usize,
    pub bugs: Vec<ExploreBug>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bug_screenshot: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct YiqDriftMetrics {
    pub diff_pixels: u64,
    pub total_pixels: u64,
    pub diff_ratio: f64,
    pub width: u32,
    pub height: u32,
    pub size_mismatch: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineVisualDrift {
    pub url: String,
    pub baseline_engine: String,
    pub compare_engine: String,
    pub diff_pixels: u64,
    pub total_pixels: u64,
    pub diff_ratio: f64,
    pub size_mismatch: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExploreReport {
    pub start_url: String,
    pub pages_visited: usize,
    pub total_bugs: usize,
    pub bugs_by_kind: BTreeMap<String, usize>,
    pub pages: Vec<ExploredPage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub engines: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visual_drifts: Vec<EngineVisualDrift>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emitted_tests_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_dir: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuditProbePayload {
    missing_h1: bool,
    duplicate_ids: usize,
    unlabeled_inputs: usize,
    positive_tabindex: usize,
    meta_viewport_locked: bool,
    load_ms: Option<u64>,
    ttfb_ms: Option<u64>,
    dom_nodes: usize,
    transfer_bytes: u64,
    mixed_content_count: usize,
    unsafe_target_blank: usize,
    inline_event_handlers: usize,
    password_over_http: bool,
    secret_storage_keys: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageProbePayload {
    title: String,
    final_url: String,
    broken_images: Vec<String>,
    horizontal_overflow_px: i64,
    missing_lang: bool,
    missing_title: bool,
    missing_main: bool,
    unnamed_buttons: usize,
    missing_img_alt: usize,
    links: Vec<String>,
}

/// Safe JS/TS string literal via `serde_json::to_string` + U+2028/U+2029 escaping.
pub fn js_string_literal(s: &str) -> String {
    serde_json::to_string(s)
        .unwrap_or_else(|_| "\"\"".to_string())
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// Strict HTTP/HTTPS URL validation: requires non-empty host and forbids control chars / whitespace.
pub fn validate_http_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        anyhow::bail!("URL must not contain whitespace or control characters");
    }
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        anyhow::bail!("requires an http:// or https:// URL (got `{trimmed}`)");
    }
    if origin_of(trimmed).is_none() {
        anyhow::bail!("URL is missing a valid host (got `{trimmed}`)");
    }
    Ok(trimmed.to_string())
}

/// Canonical origin (`scheme://host[:non_default_port]`), stripping userinfo and default ports.
pub fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url
        .strip_prefix("http://")
        .map(|r| ("http", r))
        .or_else(|| url.strip_prefix("https://").map(|r| ("https", r)))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    let host_port = authority.rsplit_once('@').map(|(_, hp)| hp).unwrap_or(authority);
    if host_port.is_empty() {
        return None;
    }
    let lower = host_port.to_ascii_lowercase();
    let normalized = if scheme == "http" {
        lower.strip_suffix(":80").unwrap_or(&lower).to_string()
    } else {
        lower.strip_suffix(":443").unwrap_or(&lower).to_string()
    };
    if normalized.is_empty() || normalized.starts_with(':') {
        return None;
    }
    Some(format!("{scheme}://{normalized}"))
}

/// Normalize crawl URL for deduplication: strip fragment, canonicalize scheme/host,
/// and strip trailing `/` on the path component only (preserving query strings intact).
pub fn normalize_crawl_url(url: &str) -> String {
    let without_hash = url.split('#').next().unwrap_or(url);
    let Some(origin) = origin_of(without_hash) else {
        return without_hash.to_string();
    };
    let after_scheme = without_hash
        .strip_prefix("http://")
        .or_else(|| without_hash.strip_prefix("https://"))
        .unwrap_or("");
    let rest = match after_scheme.find(['/', '?']) {
        Some(idx) => &after_scheme[idx..],
        None => "",
    };
    let (path, query) = match rest.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (rest, None),
    };
    let norm_path = if path.is_empty() {
        "/"
    } else if path.len() > 1 {
        path.trim_end_matches('/')
    } else {
        path
    };
    match query {
        Some(q) => format!("{origin}{norm_path}?{q}"),
        None => format!("{origin}{norm_path}"),
    }
}

fn percent_decode_lossy(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Check path and query (after percent-decoding) for destructive-looking tokens.
pub fn is_destructive_url(url: &str) -> bool {
    let after_scheme = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .unwrap_or(url);
    let tail = match after_scheme.find(['/', '?', '#']) {
        Some(idx) => &after_scheme[idx..],
        None => "",
    };
    let decoded = percent_decode_lossy(tail).to_ascii_lowercase();
    const TOKENS: &[&str] = &[
        "logout",
        "log-out",
        "log_out",
        "signout",
        "sign-out",
        "sign_out",
        "delete",
        "remove",
        "destroy",
        "deactivate",
        "cancel-subscription",
        "checkout/confirm",
        "purchase",
    ];
    TOKENS.iter().any(|t| decoded.contains(t))
}

fn is_sensitive_param_key(raw_key: &str) -> bool {
    let k = percent_decode_lossy(raw_key).to_ascii_lowercase();
    const SUBSTRINGS: &[&str] = &[
        "token",
        "secret",
        "password",
        "passwd",
        "pwd",
        "api_key",
        "apikey",
        "api-key",
        "private_key",
        "auth",
        "jwt",
        "bearer",
        "session",
        "sig",
        "signature",
        "code",
    ];
    SUBSTRINGS.iter().any(|s| k.contains(s))
}

fn redact_param_list(list: &str) -> String {
    list.split('&')
        .map(|pair| {
            if let Some((k, _)) = pair.split_once('=') {
                if is_sensitive_param_key(k) {
                    return format!("{k}=<redacted>");
                }
            }
            pair.to_string()
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Redact userinfo (`user:pass@`), sensitive query params, and sensitive fragment params from a URL.
pub fn redact_url_secrets(raw: &str) -> String {
    let (scheme_prefix, rest) = if let Some(r) = raw.strip_prefix("http://") {
        ("http://", r)
    } else if let Some(r) = raw.strip_prefix("https://") {
        ("https://", r)
    } else {
        return raw.to_string();
    };

    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let after_auth = &rest[auth_end..];
    let clean_auth = match authority.rsplit_once('@') {
        Some((_, host_port)) => format!("<redacted>@{host_port}"),
        None => authority.to_string(),
    };

    let (before_hash, hash) = match after_auth.split_once('#') {
        Some((bh, h)) => (bh, Some(h)),
        None => (after_auth, None),
    };
    let (path, query) = match before_hash.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (before_hash, None),
    };

    let mut out = format!("{scheme_prefix}{clean_auth}{path}");
    if let Some(q) = query {
        out.push('?');
        out.push_str(&redact_param_list(q));
    }
    if let Some(h) = hash {
        out.push('#');
        if h.contains('=') {
            out.push_str(&redact_param_list(h));
        } else {
            out.push_str(h);
        }
    }
    out
}

/// Scan free-form log/telemetry text and redact any embedded `http://` or `https://` URLs.
pub fn redact_embedded_urls(text: &str) -> String {
    text.split_whitespace()
        .map(|tok| {
            if tok.starts_with("http://") || tok.starts_with("https://") {
                redact_url_secrets(tok)
            } else {
                tok.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn build_globset(patterns: &[String]) -> Result<Option<GlobSet>> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut b = GlobSetBuilder::new();
    for p in patterns {
        b.add(Glob::new(p).with_context(|| format!("invalid glob pattern `{p}`"))?);
    }
    Ok(Some(b.build()?))
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Build a strict traversal-safe WebP filename for a bug screenshot (uses pathname only, no secrets).
pub fn sanitize_bug_filename(index: usize, url: &str) -> String {
    let path_part = pathname_of(url);
    let mut slug = String::new();
    for ch in path_part.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
        if slug.len() >= 48 {
            break;
        }
    }
    let slug = slug.trim_matches('-');
    let label = if slug.is_empty() { "root" } else { slug };
    format!("bug-{:03}-{label}.webp", index + 1)
}

fn is_safe_bug_rel_path(rel: &str) -> bool {
    rel.starts_with("bugs/")
        && rel.ends_with(".webp")
        && !rel.contains("..")
        && !rel.contains('\\')
        && rel[5..rel.len() - 5]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn write_file_0600(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if fs::symlink_metadata(parent).is_ok_and(|m| m.file_type().is_symlink()) {
        anyhow::bail!("refusing to write through symlink directory `{}`", parent.display());
    }
    fs::create_dir_all(parent)?;
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        anyhow::bail!("refusing to overwrite symlink `{}`", path.display());
    }

    let seq = TMP_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("capture.webp");
    let tmp_path = parent.join(format!(".tmp-{}-{seq}-{fname}", std::process::id()));

    let mut open_opts = fs::OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.mode(0o600);
    }
    let write_res: Result<()> = (|| {
        let mut f = open_opts.open(&tmp_path)?;
        f.write_all(bytes)?;
        f.flush()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

/// Compute NTSC YIQ perceptual color distance between two encoded images (WebP/PNG).
pub fn compute_yiq_visual_drift(
    baseline_bytes: &[u8],
    compare_bytes: &[u8],
    threshold: f64,
) -> Result<YiqDriftMetrics> {
    let img_a = image::load_from_memory(baseline_bytes)
        .context("failed to decode baseline image")?
        .into_rgba8();
    let img_b = image::load_from_memory(compare_bytes)
        .context("failed to decode comparison image")?
        .into_rgba8();
    let (aw, ah) = img_a.dimensions();
    let (bw, bh) = img_b.dimensions();
    let size_mismatch = aw != bw || ah != bh;
    let max_w = aw.max(bw);
    let max_h = ah.max(bh);
    let total_pixels = u64::from(max_w) * u64::from(max_h);
    if total_pixels == 0 {
        return Ok(YiqDriftMetrics {
            diff_pixels: 0,
            total_pixels: 0,
            diff_ratio: 0.0,
            width: max_w,
            height: max_h,
            size_mismatch,
        });
    }

    let max_delta = 35215.0 * threshold * threshold;
    let mut diff_pixels: u64 = 0;

    for y in 0..max_h {
        for x in 0..max_w {
            if x >= aw || y >= ah || x >= bw || y >= bh {
                diff_pixels += 1;
                continue;
            }
            let pa = img_a.get_pixel(x, y).0;
            let pb = img_b.get_pixel(x, y).0;
            if pa == pb {
                continue;
            }
            // Alpha-blend over white if semi-transparent (matching pixelmatch YIQ).
            let blend = |p: [u8; 4]| -> (f64, f64, f64) {
                let a = f64::from(p[3]) / 255.0;
                if a >= 1.0 {
                    (f64::from(p[0]), f64::from(p[1]), f64::from(p[2]))
                } else {
                    (
                        255.0 + (f64::from(p[0]) - 255.0) * a,
                        255.0 + (f64::from(p[1]) - 255.0) * a,
                        255.0 + (f64::from(p[2]) - 255.0) * a,
                    )
                }
            };
            let (r1, g1, b1) = blend(pa);
            let (r2, g2, b2) = blend(pb);
            let dr = r1 - r2;
            let dg = g1 - g2;
            let db = b1 - b2;
            let dy = dr * 0.29889531 + dg * 0.58662247 + db * 0.11448223;
            let di = dr * 0.59597799 - dg * 0.27417610 - db * 0.32180189;
            let dq = dr * 0.21147017 - dg * 0.52261711 + db * 0.31114694;
            let delta = 0.5053 * dy * dy + 0.299 * di * di + 0.1957 * dq * dq;
            if delta > max_delta {
                diff_pixels += 1;
            }
        }
    }

    let raw_ratio = diff_pixels as f64 / total_pixels as f64;
    let diff_ratio = (raw_ratio * 10_000.0).round() / 10_000.0;
    Ok(YiqDriftMetrics {
        diff_pixels,
        total_pixels,
        diff_ratio,
        width: max_w,
        height: max_h,
        size_mismatch,
    })
}

fn pathname_of(url: &str) -> String {
    let after_scheme = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .unwrap_or(url);
    match after_scheme.find('/') {
        Some(idx) => after_scheme[idx..].split(['?', '#']).next().unwrap_or("/").to_string(),
        None => "/".to_string(),
    }
}

pub fn render_emitted_smoke_spec(start_url: &str, pages: &[ExploredPage]) -> String {
    let mut out = String::new();
    out.push_str("import { expect, test } from '@crewkit/playright';\n\n");
    out.push_str(&format!(
        "test.describe({}, () => {{\n",
        js_string_literal(&format!("Explored smoke suite ({start_url})"))
    ));

    let mut clean_count = 0usize;
    let mut seen_names: HashSet<String> = HashSet::new();
    for (idx, p) in pages.iter().enumerate() {
        let has_nav_err = p
            .bugs
            .iter()
            .any(|b| b.kind == ExploreBugKind::NavigationError);
        if has_nav_err {
            continue;
        }
        // Skip URLs whose query/userinfo were redacted to <redacted> so emitted specs remain runnable
        if p.url.contains("<redacted>") {
            continue;
        }
        clean_count += 1;
        let path_part = pathname_of(&p.url);
        let base_label = if p.title.trim().is_empty() {
            format!("loads {path_part}")
        } else {
            format!("loads {} ({path_part})", p.title.trim())
        };
        let test_name = if seen_names.insert(base_label.clone()) {
            base_label
        } else {
            format!("{base_label} #{}", idx + 1)
        };

        out.push_str(&format!(
            "  test({}, async ({{ page }}) => {{\n",
            js_string_literal(&test_name)
        ));
        out.push_str("    const errors: string[] = [];\n");
        out.push_str("    page.on('pageerror', (err) => errors.push(err.message));\n");
        out.push_str(&format!("    await page.goto({});\n", js_string_literal(&p.url)));
        if !p.title.trim().is_empty() {
            out.push_str(&format!(
                "    await expect(page).toHaveTitle({});\n",
                js_string_literal(p.title.trim())
            ));
        }
        out.push_str("    await expect(page.locator('body')).toBeVisible();\n");
        out.push_str("    expect(errors).toEqual([]);\n");
        out.push_str("  });\n\n");
    }

    if clean_count == 0 {
        out.push_str("  test.skip('no navigable pages discovered', async () => {});\n");
    }
    out.push_str("});\n");
    out
}

fn render_html_report(report: &ExploreReport) -> String {
    let mut rows = String::new();
    for p in &report.pages {
        let mut bug_list = String::new();
        if p.bugs.is_empty() {
            bug_list.push_str("<span class=\"ok\">Clean</span>");
        } else {
            bug_list.push_str("<ul>");
            for b in &p.bugs {
                let detail = b
                    .detail
                    .as_deref()
                    .map(|d| format!(" <code>{}</code>", html_escape(d)))
                    .unwrap_or_default();
                bug_list.push_str(&format!(
                    "<li><span class=\"badge {}\">{}</span> {}{}</li>",
                    html_escape(&b.severity),
                    html_escape(b.kind.as_str()),
                    html_escape(&b.message),
                    detail
                ));
            }
            bug_list.push_str("</ul>");
        }
        if let Some(rel) = p
            .bug_screenshot
            .as_deref()
            .filter(|r| is_safe_bug_rel_path(r))
        {
            let esc_rel = html_escape(rel);
            bug_list.push_str(&format!(
                "<div class=\"shot\"><a href=\"{esc_rel}\" target=\"_blank\" rel=\"noopener noreferrer\"><img src=\"{esc_rel}\" alt=\"Bug capture\" /></a></div>"
            ));
        }
        rows.push_str(&format!(
            "<tr><td>{}</td><td><code>{}</code></td><td>{}</td><td>{}</td></tr>\n",
            p.depth,
            html_escape(&p.url),
            html_escape(&p.title),
            bug_list
        ));
    }

    let mut drift_section = String::new();
    if !report.visual_drifts.is_empty() {
        drift_section.push_str("<h2>Cross-Engine YIQ Visual Drift</h2><table><thead><tr><th>URL</th><th>Engines</th><th>Diff Pixels</th><th>Drift</th></tr></thead><tbody>");
        for d in &report.visual_drifts {
            let pct = format!("{:.2}%", d.diff_ratio * 100.0);
            let badge_cls = if d.diff_ratio >= 0.02 || d.size_mismatch {
                "high"
            } else {
                "low"
            };
            drift_section.push_str(&format!(
                "<tr><td><code>{}</code></td><td>{} vs {}</td><td>{} / {}</td><td><span class=\"badge {}\">{}</span></td></tr>",
                html_escape(&d.url),
                html_escape(&d.baseline_engine),
                html_escape(&d.compare_engine),
                d.diff_pixels,
                d.total_pixels,
                badge_cls,
                html_escape(&pct)
            ));
        }
        drift_section.push_str("</tbody></table>");
    }

    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src 'self' data:; style-src 'unsafe-inline';" />
<title>PlayRight Explore Report</title>
<style>
  body {{ background:#060911; color:#E2E8F0; font-family:ui-sans-serif,-apple-system,sans-serif; margin:32px; }}
  h1, h2 {{ color:#F8FAFC; margin:0 0 8px; }}
  h2 {{ margin-top:28px; font-size:18px; }}
  .meta {{ color:#94A3B8; margin-bottom:24px; font-family:ui-monospace,monospace; font-size:13px; }}
  table {{ width:100%; border-collapse:collapse; background:#0B1120; border:1px solid #1E293B; }}
  th, td {{ text-align:left; padding:10px 12px; border-bottom:1px solid #1E293B; vertical-align:top; font-size:13px; }}
  th {{ background:#0F172A; color:#93C5FD; font-family:ui-monospace,monospace; font-size:12px; }}
  code {{ color:#CBD5E1; word-break:break-all; }}
  ul {{ margin:0; padding-left:18px; }}
  .ok {{ color:#34D399; font-weight:700; }}
  .badge {{ display:inline-block; padding:1px 6px; border-radius:4px; font-family:ui-monospace,monospace; font-size:11px; margin-right:6px; }}
  .high {{ background:#450A0A; color:#FCA5A5; }}
  .medium {{ background:#451A03; color:#FBBF24; }}
  .low {{ background:#1E293B; color:#94A3B8; }}
  .shot {{ margin-top:8px; }}
  .shot img {{ max-width:260px; border:1px solid #334155; border-radius:4px; }}
</style>
</head>
<body>
  <h1>PlayRight Explore Report</h1>
  <div class="meta">Start: {} · Pages visited: {} · Total bugs: {}</div>
  <table>
    <thead><tr><th>Depth</th><th>URL</th><th>Title</th><th>Findings</th></tr></thead>
    <tbody>{}</tbody>
  </table>
  {}
</body>
</html>
"#,
        html_escape(&report.start_url),
        report.pages_visited,
        report.total_bugs,
        rows,
        drift_section
    )
}

const PROBE_EXPRESSION: &str = r#"(() => {
  const brokenImages = [];
  for (const img of Array.from(document.querySelectorAll('img'))) {
    if (img.complete && img.naturalWidth === 0) {
      brokenImages.push((img.getAttribute('src') || '<inline>').slice(0, 140));
    }
  }
  const clientW = document.documentElement.clientWidth || window.innerWidth;
  const overflow = Math.max(0, Math.round(document.documentElement.scrollWidth - clientW));
  const lang = (document.documentElement.getAttribute('lang') || '').trim();
  const title = (document.title || '').trim();
  const hasMain = Boolean(document.querySelector('main, [role="main"]'));
  let unnamedButtons = 0;
  for (const b of Array.from(document.querySelectorAll('button, [role="button"]'))) {
    const label = (b.getAttribute('aria-label') || b.getAttribute('title') || b.textContent || '').trim();
    if (!label) unnamedButtons++;
  }
  let missingImgAlt = 0;
  for (const img of Array.from(document.querySelectorAll('img'))) {
    const role = (img.getAttribute('role') || '').trim();
    if (role === 'presentation' || role === 'none') continue;
    if (!img.hasAttribute('alt') && !(img.getAttribute('aria-label') || '').trim()) missingImgAlt++;
  }
  const links = [];
  const seen = new Set();
  for (const a of Array.from(document.querySelectorAll('a[href]'))) {
    try {
      const u = new URL(a.getAttribute('href'), window.location.href);
      if ((u.protocol === 'http:' || u.protocol === 'https:') && u.origin === window.location.origin) {
        u.hash = '';
        const s = u.toString();
        if (!seen.has(s)) {
          seen.add(s);
          links.push(s);
        }
      }
    } catch {}
  }
  return {
    title,
    finalUrl: window.location.href,
    brokenImages: brokenImages.slice(0, 20),
    horizontalOverflowPx: overflow,
    missingLang: !lang,
    missingTitle: !title,
    missingMain: !hasMain,
    unnamedButtons,
    missingImgAlt,
    links: links.slice(0, 100)
  };
})()"#;

const AUDIT_PROBE_EXPRESSION: &str = r#"(() => {
  const missingH1 = !document.querySelector('h1');
  const seenIds = new Set();
  let duplicateIds = 0;
  for (const el of Array.from(document.querySelectorAll('[id]'))) {
    const id = el.getAttribute('id') || '';
    if (!id) continue;
    if (seenIds.has(id)) duplicateIds++;
    else seenIds.add(id);
  }
  let unlabeledInputs = 0;
  for (const inp of Array.from(document.querySelectorAll('input:not([type="hidden"]), select, textarea'))) {
    const id = inp.getAttribute('id');
    const hasFor = id ? Boolean(document.querySelector(`label[for="${CSS.escape(id)}"]`)) : false;
    const hasWrap = Boolean(inp.closest('label'));
    const hasAria = Boolean((inp.getAttribute('aria-label') || inp.getAttribute('aria-labelledby') || '').trim());
    if (!hasFor && !hasWrap && !hasAria) unlabeledInputs++;
  }
  let positiveTabindex = 0;
  for (const el of Array.from(document.querySelectorAll('[tabindex]'))) {
    const v = parseInt(el.getAttribute('tabindex') || '0', 10);
    if (Number.isFinite(v) && v > 0) positiveTabindex++;
  }
  const vpMeta = document.querySelector('meta[name="viewport"]');
  const vpContent = (vpMeta ? vpMeta.getAttribute('content') || '' : '').toLowerCase();
  const metaViewportLocked = vpContent.includes('user-scalable=no') || vpContent.includes('maximum-scale=1');

  const nav = performance.getEntriesByType('navigation')[0];
  const loadMs = nav && nav.loadEventEnd > 0 ? Math.round(nav.loadEventEnd) : null;
  const ttfbMs = nav && nav.responseStart > 0 ? Math.round(nav.responseStart) : null;
  const domNodes = document.getElementsByTagName('*').length;
  let transferBytes = 0;
  for (const r of performance.getEntriesByType('resource')) {
    if (typeof r.transferSize === 'number' && r.transferSize > 0) transferBytes += r.transferSize;
  }

  let mixedContentCount = 0;
  if (window.location.protocol === 'https:') {
    for (const el of Array.from(document.querySelectorAll('img[src], script[src], link[href], iframe[src]'))) {
      const u = (el.getAttribute('src') || el.getAttribute('href') || '').trim().toLowerCase();
      if (u.startsWith('http://')) mixedContentCount++;
    }
  }
  let unsafeTargetBlank = 0;
  for (const a of Array.from(document.querySelectorAll('a[target="_blank"]'))) {
    const rel = (a.getAttribute('rel') || '').toLowerCase();
    if (!rel.includes('noopener') && !rel.includes('noreferrer')) unsafeTargetBlank++;
  }
  let inlineEventHandlers = 0;
  for (const el of Array.from(document.querySelectorAll('*'))) {
    for (const attr of Array.from(el.attributes)) {
      if (attr.name.toLowerCase().startsWith('on')) {
        inlineEventHandlers++;
        break;
      }
    }
  }
  const passwordOverHttp = window.location.protocol === 'http:'
    && window.location.hostname !== 'localhost'
    && window.location.hostname !== '127.0.0.1'
    && Boolean(document.querySelector('input[type="password"]'));
  const secretStorageKeys = [];
  const secretKeyRe = /(token|secret|password|apikey|api_key|jwt|bearer|auth)/i;
  for (const getStore of [() => window.localStorage, () => window.sessionStorage]) {
    try {
      const store = getStore();
      if (!store) continue;
      for (let i = 0; i < store.length; i++) {
        const k = store.key(i);
        if (k && secretKeyRe.test(k) && secretStorageKeys.length < 10) {
          secretStorageKeys.push(k.slice(0, 64));
        }
      }
    } catch {}
  }

  return {
    missingH1,
    duplicateIds,
    unlabeledInputs,
    positiveTabindex,
    metaViewportLocked,
    loadMs,
    ttfbMs,
    domNodes,
    transferBytes,
    mixedContentCount,
    unsafeTargetBlank,
    inlineEventHandlers,
    passwordOverHttp,
    secretStorageKeys
  };
})()"#;

async fn run_audit_probe(
    paths: &RuntimePaths,
    session_id: &str,
    timeout_ms: Option<u64>,
) -> Option<AuditProbePayload> {
    let resp = send_command(
        paths,
        session_id,
        Command::Eval(EvalOpts {
            expression: AUDIT_PROBE_EXPRESSION.to_string(),
            timeout_ms: timeout_ms.or(Some(10_000)),
        }),
        true,
    )
    .await
    .ok()?;
    if resp.status != ResponseStatus::Ok {
        return None;
    }
    let Some(ResponsePayload::EvalResult(val)) = resp.data else {
        return None;
    };
    serde_json::from_value::<AuditProbePayload>(val).ok()
}

async fn capture_page_webp(paths: &RuntimePaths, session_id: &str) -> Option<Vec<u8>> {
    let resp = send_command(
        paths,
        session_id,
        Command::Snap(SnapOpts {
            full_page: false,
            raw_only: true,
            cached: false,
            out_path: None,
        }),
        true,
    )
    .await
    .ok()?;
    if resp.status != ResponseStatus::Ok {
        return None;
    }
    let Some(ResponsePayload::Capsule(cap)) = resp.data else {
        return None;
    };
    let path = cap.raw_frame_path.or(cap.frame_path)?;
    fs::read(path).ok()
}

pub async fn run_explore_command(paths: &RuntimePaths, opts: ExploreOpts) -> Result<i32> {
    let start_url = validate_http_url(&opts.url)?;
    if !opts.allow_destructive && is_destructive_url(&start_url) {
        anyhow::bail!(
            "starting URL looks destructive (`{}`); pass --allow-destructive to crawl it explicitly",
            redact_url_secrets(&start_url)
        );
    }
    let audit_gates = match opts.audit.as_deref() {
        Some(raw) => parse_explore_audit_gates(raw)?,
        None => ExploreAuditGates::default(),
    };
    let parsed_engines = parse_explore_engines(
        opts.engines.as_deref(),
        opts.engine,
        cfg!(target_os = "macos"),
    )?;
    for w in &parsed_engines.warnings {
        eprintln!("{w}");
    }
    let primary_engine = parsed_engines.engines[0];
    let multi_engine = parsed_engines.engines.len() > 1;
    let mut active_origin = origin_of(&start_url)
        .ok_or_else(|| anyhow::anyhow!("could not determine origin of `{start_url}`"))?;
    let max_pages = opts.max_pages;
    let max_depth = opts.max_depth;
    let include_globs = build_globset(&opts.include)?;
    let exclude_globs = build_globset(&opts.exclude)?;

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let session_id = format!("explore-{}-{ts}", std::process::id());

    let mut queue: VecDeque<(String, usize)> = VecDeque::new();
    let mut visited: HashSet<String> = HashSet::new();
    visited.insert(normalize_crawl_url(&start_url));
    queue.push_back((start_url.clone(), 0));

    let mut explored_pages: Vec<ExploredPage> = Vec::new();
    let mut bugs_by_kind: BTreeMap<String, usize> = BTreeMap::new();
    let mut primary_captures: HashMap<String, Vec<u8>> = HashMap::new();
    let mut route_urls: Vec<String> = Vec::new();
    let mut auth_attached = false;
    let bugs_dir = opts
        .out_dir
        .as_ref()
        .map(|d| d.join("bugs"))
        .unwrap_or_else(|| PathBuf::from(".playright/explore-bugs"));

    let crawl_res: Result<()> = async {
        while let Some((url, depth)) = queue.pop_front() {
            if explored_pages.len() >= max_pages {
                break;
            }
            let mut bugs: Vec<ExploreBug> = Vec::new();

            let open_resp = send_command(
                paths,
                &session_id,
                Command::Open(OpenOpts {
                    url: url.clone(),
                    engine: Some(primary_engine),
                    as_profile: if !auth_attached {
                        opts.as_profile.clone()
                    } else {
                        None
                    },
                    viewport: None,
                    snap: false,
                    strict_settle: false,
                    timeout_ms: opts.timeout_ms,
                    wait_until: None,
                }),
                true,
            )
            .await;

            match open_resp {
                Ok(resp) if resp.status == ResponseStatus::Ok => {
                    auth_attached = true;
                }
                Ok(resp) => {
                    let msg = resp
                        .error
                        .map(|e| redact_embedded_urls(&e.message))
                        .unwrap_or_else(|| "Navigation failed".to_string());
                    bugs.push(ExploreBug {
                        kind: ExploreBugKind::NavigationError,
                        severity: "high".to_string(),
                        message: msg,
                        detail: Some(redact_url_secrets(&url)),
                    });
                    for b in &bugs {
                        *bugs_by_kind
                            .entry(b.kind.as_str().to_string())
                            .or_insert(0) += 1;
                    }
                    explored_pages.push(ExploredPage {
                        url: redact_url_secrets(&url),
                        depth,
                        title: String::new(),
                        links_discovered: 0,
                        bugs,
                        bug_screenshot: None,
                    });
                    continue;
                }
                Err(err) => {
                    // Fail fast on daemon/transport errors on hop 0 instead of masking infra errors as exit 0
                    if explored_pages.is_empty() {
                        return Err(err).context("failed to communicate with playrightd");
                    }
                    bugs.push(ExploreBug {
                        kind: ExploreBugKind::NavigationError,
                        severity: "high".to_string(),
                        message: redact_embedded_urls(&err.to_string()),
                        detail: Some(redact_url_secrets(&url)),
                    });
                    for b in &bugs {
                        *bugs_by_kind
                            .entry(b.kind.as_str().to_string())
                            .or_insert(0) += 1;
                    }
                    explored_pages.push(ExploredPage {
                        url: redact_url_secrets(&url),
                        depth,
                        title: String::new(),
                        links_discovered: 0,
                        bugs,
                        bug_screenshot: None,
                    });
                    continue;
                }
            }

            // Collect DOM & link probe
            let eval_resp = send_command(
                paths,
                &session_id,
                Command::Eval(EvalOpts {
                    expression: PROBE_EXPRESSION.to_string(),
                    timeout_ms: opts.timeout_ms.or(Some(10_000)),
                }),
                true,
            )
            .await;

            let mut page_title = String::new();
            let mut final_url = url.clone();
            let mut discovered_links: Vec<String> = Vec::new();

            match eval_resp {
                Ok(resp) if resp.status == ResponseStatus::Ok => {
                    if let Some(ResponsePayload::EvalResult(val)) = resp.data {
                        match serde_json::from_value::<PageProbePayload>(val) {
                            Ok(probe) => {
                                page_title = probe.title;
                                final_url = probe.final_url;
                                discovered_links = probe.links;

                                // Handle canonical origin redirect on hop 0; skip off-origin redirects on deeper hops
                                if let Some(final_origin) = origin_of(&final_url) {
                                    if final_origin != active_origin {
                                        if explored_pages.is_empty() && depth == 0 {
                                            active_origin = final_origin;
                                        } else {
                                            discovered_links.clear();
                                        }
                                    }
                                }
                                visited.insert(normalize_crawl_url(&final_url));

                                for src in probe.broken_images {
                                    bugs.push(ExploreBug {
                                        kind: ExploreBugKind::BrokenImage,
                                        severity: "medium".to_string(),
                                        message: "Image failed to load (naturalWidth === 0)".to_string(),
                                        detail: Some(redact_url_secrets(&src)),
                                    });
                                }
                                if probe.horizontal_overflow_px > 2 {
                                    bugs.push(ExploreBug {
                                        kind: ExploreBugKind::HorizontalOverflow,
                                        severity: "medium".to_string(),
                                        message: format!(
                                            "Horizontal overflow detected (+{}px beyond viewport)",
                                            probe.horizontal_overflow_px
                                        ),
                                        detail: None,
                                    });
                                }
                                if probe.missing_lang {
                                    bugs.push(ExploreBug {
                                        kind: ExploreBugKind::Accessibility,
                                        severity: "low".to_string(),
                                        message: "<html> is missing a lang attribute".to_string(),
                                        detail: None,
                                    });
                                }
                                if probe.missing_title {
                                    bugs.push(ExploreBug {
                                        kind: ExploreBugKind::Accessibility,
                                        severity: "low".to_string(),
                                        message: "Document is missing a non-empty <title>".to_string(),
                                        detail: None,
                                    });
                                }
                                if probe.missing_main {
                                    bugs.push(ExploreBug {
                                        kind: ExploreBugKind::Accessibility,
                                        severity: "low".to_string(),
                                        message: "Page is missing a <main> landmark".to_string(),
                                        detail: None,
                                    });
                                }
                                if probe.unnamed_buttons > 0 {
                                    bugs.push(ExploreBug {
                                        kind: ExploreBugKind::Accessibility,
                                        severity: "medium".to_string(),
                                        message: format!(
                                            "{} button(s) have no accessible name",
                                            probe.unnamed_buttons
                                        ),
                                        detail: None,
                                    });
                                }
                                if probe.missing_img_alt > 0 {
                                    bugs.push(ExploreBug {
                                        kind: ExploreBugKind::Accessibility,
                                        severity: "medium".to_string(),
                                        message: format!(
                                            "{} <img> element(s) are missing an alt attribute",
                                            probe.missing_img_alt
                                        ),
                                        detail: None,
                                    });
                                }
                            }
                            Err(e) => {
                                bugs.push(ExploreBug {
                                    kind: ExploreBugKind::ProbeError,
                                    severity: "medium".to_string(),
                                    message: format!("DOM probe returned unexpected payload: {e}"),
                                    detail: None,
                                });
                            }
                        }
                    }
                }
                Ok(resp) => {
                    let msg = resp
                        .error
                        .map(|e| redact_embedded_urls(&e.message))
                        .unwrap_or_else(|| "DOM probe failed".to_string());
                    bugs.push(ExploreBug {
                        kind: ExploreBugKind::ProbeError,
                        severity: "medium".to_string(),
                        message: msg,
                        detail: None,
                    });
                }
                Err(err) => {
                    bugs.push(ExploreBug {
                        kind: ExploreBugKind::ProbeError,
                        severity: "medium".to_string(),
                        message: redact_embedded_urls(&err.to_string()),
                        detail: None,
                    });
                }
            }

            // Collect console errors
            match send_command(
                paths,
                &session_id,
                Command::GetConsole {
                    errors_only: true,
                    clear: true,
                    limit: 50,
                },
                true,
            )
            .await
            {
                Ok(resp) if resp.status == ResponseStatus::Ok => {
                    if let Some(ResponsePayload::TelemetryList(events)) = resp.data {
                        for ev in events {
                            let raw_msg = match ev.kind {
                                TelemetryEventKind::ConsoleError { message, .. }
                                | TelemetryEventKind::UncaughtError { message, .. }
                                | TelemetryEventKind::ConsoleWarn { message, .. }
                                | TelemetryEventKind::ConsoleInfo { message, .. } => message,
                                _ => continue,
                            };
                            let redacted = redact_embedded_urls(&raw_msg);
                            bugs.push(ExploreBug {
                                kind: ExploreBugKind::ConsoleError,
                                severity: "high".to_string(),
                                message: redacted.chars().take(200).collect(),
                                detail: None,
                            });
                        }
                    }
                }
                _ => {}
            }

            // Collect failed network requests (HTTP >= 400 or failed)
            match send_command(
                paths,
                &session_id,
                Command::GetNetwork {
                    errors_only: true,
                    clear: true,
                    limit: 50,
                    since_seq: 0,
                    include_started: false,
                },
                true,
            )
            .await
            {
                Ok(resp) if resp.status == ResponseStatus::Ok => {
                    if let Some(ResponsePayload::TelemetryList(events)) = resp.data {
                        for ev in events {
                            let (method, req_url, status) = match ev.kind {
                                TelemetryEventKind::HttpFailure {
                                    method,
                                    url,
                                    status,
                                    ..
                                }
                                | TelemetryEventKind::HttpRequest {
                                    method,
                                    url,
                                    status,
                                    ..
                                } => (method, url, status),
                                _ => continue,
                            };
                            bugs.push(ExploreBug {
                                kind: ExploreBugKind::NetworkError,
                                severity: "high".to_string(),
                                message: format!(
                                    "HTTP {status} {method} {}",
                                    redact_url_secrets(&req_url)
                                ),
                                detail: None,
                            });
                        }
                    }
                }
                _ => {}
            }

            // Enqueue same-origin links within depth & glob filters
            let mut enqueued = 0usize;
            if depth < max_depth {
                for link in &discovered_links {
                    if origin_of(link).as_deref() != Some(active_origin.as_str()) {
                        continue;
                    }
                    if !opts.allow_destructive && is_destructive_url(link) {
                        continue;
                    }
                    if let Some(ref inc) = include_globs {
                        if !inc.is_match(link) {
                            continue;
                        }
                    }
                    if let Some(ref exc) = exclude_globs {
                        if exc.is_match(link) {
                            continue;
                        }
                    }
                    let norm = normalize_crawl_url(link);
                    if visited.insert(norm) {
                        queue.push_back((link.clone(), depth + 1));
                        enqueued += 1;
                    }
                }
            }

            // Optional passive quality audit probe (--audit a11y,perf,security|all)
            let audit_payload = if audit_gates.any() {
                run_audit_probe(paths, &session_id, opts.timeout_ms).await
            } else {
                None
            };
            if let Some(audit) = audit_payload {
                if audit_gates.a11y {
                    if audit.missing_h1 {
                        bugs.push(ExploreBug {
                            kind: ExploreBugKind::Accessibility,
                            severity: "low".to_string(),
                            message: "Page is missing an <h1> heading".to_string(),
                            detail: None,
                        });
                    }
                    if audit.duplicate_ids > 0 {
                        bugs.push(ExploreBug {
                            kind: ExploreBugKind::Accessibility,
                            severity: "medium".to_string(),
                            message: format!(
                                "{} duplicate active DOM id(s) detected",
                                audit.duplicate_ids
                            ),
                            detail: None,
                        });
                    }
                    if audit.unlabeled_inputs > 0 {
                        bugs.push(ExploreBug {
                            kind: ExploreBugKind::Accessibility,
                            severity: "medium".to_string(),
                            message: format!(
                                "{} form control(s) have no accessible label",
                                audit.unlabeled_inputs
                            ),
                            detail: None,
                        });
                    }
                    if audit.positive_tabindex > 0 {
                        bugs.push(ExploreBug {
                            kind: ExploreBugKind::Accessibility,
                            severity: "low".to_string(),
                            message: format!(
                                "{} element(s) use positive tabindex",
                                audit.positive_tabindex
                            ),
                            detail: None,
                        });
                    }
                    if audit.meta_viewport_locked {
                        bugs.push(ExploreBug {
                            kind: ExploreBugKind::Accessibility,
                            severity: "medium".to_string(),
                            message: "meta[name=viewport] disables pinch-to-zoom".to_string(),
                            detail: None,
                        });
                    }
                }
                if audit_gates.perf {
                    if let Some(load_ms) = audit.load_ms.filter(|&ms| ms > 4_000) {
                        bugs.push(ExploreBug {
                            kind: ExploreBugKind::Performance,
                            severity: "medium".to_string(),
                            message: format!("Slow page load: {load_ms}ms (> 4000ms budget)"),
                            detail: None,
                        });
                    }
                    if let Some(ttfb_ms) = audit.ttfb_ms.filter(|&ms| ms > 1_200) {
                        bugs.push(ExploreBug {
                            kind: ExploreBugKind::Performance,
                            severity: "medium".to_string(),
                            message: format!("High TTFB: {ttfb_ms}ms (> 1200ms budget)"),
                            detail: None,
                        });
                    }
                    if audit.dom_nodes > 2_500 {
                        bugs.push(ExploreBug {
                            kind: ExploreBugKind::Performance,
                            severity: "low".to_string(),
                            message: format!(
                                "Large DOM size: {} nodes (> 2500 budget)",
                                audit.dom_nodes
                            ),
                            detail: None,
                        });
                    }
                    if audit.transfer_bytes > 5_000_000 {
                        bugs.push(ExploreBug {
                            kind: ExploreBugKind::Performance,
                            severity: "medium".to_string(),
                            message: format!(
                                "Heavy page transfer: {:.2} MB (> 5 MB budget)",
                                audit.transfer_bytes as f64 / (1024.0 * 1024.0)
                            ),
                            detail: None,
                        });
                    }
                }
                if audit_gates.security {
                    if audit.mixed_content_count > 0 {
                        bugs.push(ExploreBug {
                            kind: ExploreBugKind::Security,
                            severity: "high".to_string(),
                            message: format!(
                                "{} mixed-content http:// subresource(s) on HTTPS page",
                                audit.mixed_content_count
                            ),
                            detail: None,
                        });
                    }
                    if audit.unsafe_target_blank > 0 {
                        bugs.push(ExploreBug {
                            kind: ExploreBugKind::Security,
                            severity: "low".to_string(),
                            message: format!(
                                "{} target=\"_blank\" link(s) missing rel=\"noopener\"",
                                audit.unsafe_target_blank
                            ),
                            detail: None,
                        });
                    }
                    if audit.inline_event_handlers > 0 {
                        bugs.push(ExploreBug {
                            kind: ExploreBugKind::Security,
                            severity: "low".to_string(),
                            message: format!(
                                "{} element(s) use inline on* event handlers",
                                audit.inline_event_handlers
                            ),
                            detail: None,
                        });
                    }
                    if audit.password_over_http {
                        bugs.push(ExploreBug {
                            kind: ExploreBugKind::Security,
                            severity: "high".to_string(),
                            message: "Password input rendered over insecure HTTP".to_string(),
                            detail: None,
                        });
                    }
                    if !audit.secret_storage_keys.is_empty() {
                        bugs.push(ExploreBug {
                            kind: ExploreBugKind::Security,
                            severity: "medium".to_string(),
                            message: format!(
                                "Sensitive key name(s) in Web Storage: {}",
                                audit.secret_storage_keys.join(", ")
                            ),
                            detail: None,
                        });
                    }
                    if redact_url_secrets(&final_url).contains("<redacted>") {
                        bugs.push(ExploreBug {
                            kind: ExploreBugKind::Security,
                            severity: "high".to_string(),
                            message: "Sensitive credential/token parameter detected in page URL".to_string(),
                            detail: Some(redact_url_secrets(&final_url)),
                        });
                    }
                }
            }

            // Capture WebP screenshot when multi-engine drift comparison or --capture-bugs needs it.
            let captured_webp = if multi_engine || (opts.capture_bugs && !bugs.is_empty()) {
                capture_page_webp(paths, &session_id).await
            } else {
                None
            };
            if let Some(bytes) = captured_webp.as_ref().filter(|_| multi_engine) {
                primary_captures.insert(final_url.clone(), bytes.clone());
                route_urls.push(final_url.clone());
            }
            let mut bug_screenshot: Option<String> = None;
            if let Some(bytes) = captured_webp
                .as_ref()
                .filter(|_| opts.capture_bugs && !bugs.is_empty())
            {
                let fname = sanitize_bug_filename(explored_pages.len(), &final_url);
                let target_path = bugs_dir.join(&fname);
                if write_file_0600(&target_path, bytes).is_ok() {
                    bug_screenshot = Some(format!("bugs/{fname}"));
                }
            }

            for b in &bugs {
                *bugs_by_kind
                    .entry(b.kind.as_str().to_string())
                    .or_insert(0) += 1;
            }

            explored_pages.push(ExploredPage {
                url: redact_url_secrets(&final_url),
                depth,
                title: page_title,
                links_discovered: enqueued,
                bugs,
                bug_screenshot,
            });
        }
        Ok(())
    }
    .await;

    // Close the dedicated explore session cleanly (auto_spawn = false so dead daemon isn't respawned)
    let _ = send_command(
        paths,
        &session_id,
        Command::CloseSession {
            target_session: Some(session_id.clone()),
            all: false,
        },
        false,
    )
    .await;

    crawl_res?;

    // Secondary engine replay for cross-engine YIQ visual drift (--engines chromium,webkit).
    let mut visual_drifts: Vec<EngineVisualDrift> = Vec::new();
    if multi_engine && !route_urls.is_empty() {
        for &compare_eng in &parsed_engines.engines[1..] {
            let cmp_session = format!(
                "explore-{}-{ts}-{}",
                std::process::id(),
                engine_kind_label(compare_eng)
            );
            let mut cmp_auth_attached = false;
            for route in &route_urls {
                let Some(baseline_bytes) = primary_captures.get(route) else {
                    continue;
                };
                let open_ok = send_command(
                    paths,
                    &cmp_session,
                    Command::Open(OpenOpts {
                        url: route.clone(),
                        engine: Some(compare_eng),
                        as_profile: if !cmp_auth_attached {
                            opts.as_profile.clone()
                        } else {
                            None
                        },
                        viewport: None,
                        snap: false,
                        strict_settle: false,
                        timeout_ms: opts.timeout_ms,
                        wait_until: None,
                    }),
                    true,
                )
                .await
                .is_ok_and(|r| r.status == ResponseStatus::Ok);
                if !open_ok {
                    continue;
                }
                cmp_auth_attached = true;
                let Some(cmp_bytes) = capture_page_webp(paths, &cmp_session).await else {
                    continue;
                };
                if let Ok(metrics) = compute_yiq_visual_drift(baseline_bytes, &cmp_bytes, 0.1) {
                    let redacted_route = redact_url_secrets(route);
                    let drift = EngineVisualDrift {
                        url: redacted_route.clone(),
                        baseline_engine: engine_kind_label(primary_engine).to_string(),
                        compare_engine: engine_kind_label(compare_eng).to_string(),
                        diff_pixels: metrics.diff_pixels,
                        total_pixels: metrics.total_pixels,
                        diff_ratio: metrics.diff_ratio,
                        size_mismatch: metrics.size_mismatch,
                    };
                    let has_drift = metrics.diff_ratio >= 0.02 || metrics.size_mismatch;
                    if let Some(page) = explored_pages
                        .iter_mut()
                        .find(|p| has_drift && p.url == redacted_route)
                    {
                        let bug = ExploreBug {
                            kind: ExploreBugKind::VisualDrift,
                            severity: "medium".to_string(),
                            message: format!(
                                "Cross-engine YIQ visual drift ({} vs {}): {:.2}% ({} px)",
                                drift.baseline_engine,
                                drift.compare_engine,
                                drift.diff_ratio * 100.0,
                                drift.diff_pixels
                            ),
                            detail: None,
                        };
                        *bugs_by_kind
                            .entry(bug.kind.as_str().to_string())
                            .or_insert(0) += 1;
                        page.bugs.push(bug);
                    }
                    visual_drifts.push(drift);
                }
            }
            let _ = send_command(
                paths,
                &cmp_session,
                Command::CloseSession {
                    target_session: Some(cmp_session.clone()),
                    all: false,
                },
                false,
            )
            .await;
        }
    }

    let total_bugs: usize = explored_pages.iter().map(|p| p.bugs.len()).sum();
    let mut emitted_tests_path = None;
    if let Some(ref spec_path) = opts.emit_tests {
        if let Some(parent) = spec_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let spec_src = render_emitted_smoke_spec(&redact_url_secrets(&start_url), &explored_pages);
        fs::write(spec_path, spec_src)?;
        emitted_tests_path = Some(spec_path.display().to_string());
    }

    let mut report = ExploreReport {
        start_url: redact_url_secrets(&start_url),
        pages_visited: explored_pages.len(),
        total_bugs,
        bugs_by_kind,
        pages: explored_pages,
        engines: parsed_engines
            .engines
            .iter()
            .map(|e| engine_kind_label(*e).to_string())
            .collect(),
        visual_drifts,
        warnings: parsed_engines.warnings,
        emitted_tests_path,
        report_dir: None,
    };

    if let Some(ref out_dir) = opts.out_dir {
        fs::create_dir_all(out_dir)?;
        let json_path = out_dir.join("report.json");
        let html_path = out_dir.join("index.html");
        report.report_dir = Some(out_dir.display().to_string());
        fs::write(&json_path, serde_json::to_string_pretty(&report)?)?;
        fs::write(&html_path, render_html_report(&report))?;
    }

    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "PlayRight Explore — {} page(s) visited, {} bug(s) found",
            report.pages_visited, report.total_bugs
        );
        for p in &report.pages {
            if p.bugs.is_empty() {
                println!("  ✓ [d={}] {} ({})", p.depth, p.url, p.title);
            } else {
                println!(
                    "  ✘ [d={}] {} ({}) — {} finding(s)",
                    p.depth,
                    p.url,
                    p.title,
                    p.bugs.len()
                );
                for b in &p.bugs {
                    println!("      [{}] {}: {}", b.severity, b.kind.as_str(), b.message);
                }
            }
        }
        if let Some(ref sp) = report.emitted_tests_path {
            println!("Emitted smoke spec: {sp}");
        }
        if let Some(ref out_dir) = opts.out_dir {
            println!("Report written to: {}", out_dir.join("index.html").display());
        }
    }

    if opts.fail_on_bugs && report.total_bugs > 0 {
        Ok(1)
    } else {
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_http_urls_and_detects_destructive_paths_including_query_and_encoding() {
        assert!(validate_http_url("https://example.com").is_ok());
        assert!(validate_http_url("http://127.0.0.1:3000/app").is_ok());
        assert!(validate_http_url("http://").is_err());
        assert!(validate_http_url("file:///etc/passwd").is_err());
        assert!(validate_http_url("javascript:alert(1)").is_err());

        assert!(is_destructive_url("https://app.test/account/logout"));
        assert!(is_destructive_url("https://app.test?action=delete"));
        assert!(is_destructive_url("https://app.test/%6cogout"));
        assert!(!is_destructive_url("https://app.test/dashboard"));
    }

    #[test]
    fn redacts_userinfo_query_fragment_and_embedded_urls_and_safely_escapes_ts() {
        assert_eq!(
            redact_url_secrets("https://alice:s3cr3t@app.test/cb?token=abc&page=2#access_token=xyz"),
            "https://<redacted>@app.test/cb?token=<redacted>&page=2#access_token=<redacted>"
        );
        assert_eq!(
            redact_embedded_urls("GET https://api.test/v1?api_key=abc -> 500 Internal"),
            "GET https://api.test/v1?api_key=<redacted> -> 500 Internal"
        );
        assert_eq!(origin_of("https://user:pw@Example.COM:443/a"), Some("https://example.com".to_string()));
        assert_eq!(
            normalize_crawl_url("https://Example.COM:443/search/?path=/foo/#top"),
            "https://example.com/search?path=/foo/"
        );

        let pages = vec![ExploredPage {
            url: "http://localhost:3000/pricing".to_string(),
            depth: 1,
            title: "Evil \\'\nTitle".to_string(),
            links_discovered: 3,
            bugs: Vec::new(),
            bug_screenshot: None,
        }];
        let spec = render_emitted_smoke_spec("http://localhost:3000", &pages);
        assert!(spec.contains("await page.goto(\"http://localhost:3000/pricing\");"));
        assert!(spec.contains("await expect(page).toHaveTitle(\"Evil \\\\'\\nTitle\");"));
    }

    #[test]
    fn parse_explore_audit_and_engines_flags_with_non_macos_webkit_skip() {
        let all = parse_explore_audit_gates("all").expect("all gates");
        assert!(all.a11y && all.perf && all.security);
        let partial = parse_explore_audit_gates("a11y,security").expect("partial gates");
        assert!(partial.a11y && !partial.perf && partial.security);
        assert!(parse_explore_audit_gates("bogus").is_err());
        assert!(parse_explore_audit_gates(" , ").is_err());

        let mac = parse_explore_engines(Some("chromium,webkit"), None, true)
            .expect("dual engine on macOS");
        assert_eq!(mac.engines, vec![EngineKind::Chromium, EngineKind::WebKit]);
        assert!(mac.warnings.is_empty());

        let linux = parse_explore_engines(Some("both"), None, false)
            .expect("graceful webkit skip on non-macOS");
        assert_eq!(linux.engines, vec![EngineKind::Chromium]);
        assert_eq!(linux.warnings.len(), 1);
        assert!(linux.warnings[0].contains("skipping webkit"));

        assert!(parse_explore_engines(Some("webkit"), None, false).is_err());
        assert!(parse_explore_engines(Some("chromium"), Some(EngineKind::Chromium), true).is_err());
    }

    #[test]
    fn yiq_visual_drift_detects_identical_and_divergent_images() {
        let make_png = |rgba: [u8; 4]| -> Vec<u8> {
            let img = image::RgbaImage::from_pixel(4, 4, image::Rgba(rgba));
            let mut buf = std::io::Cursor::new(Vec::new());
            img.write_to(&mut buf, image::ImageFormat::Png).expect("encode png");
            buf.into_inner()
        };
        let white = make_png([255, 255, 255, 255]);
        let black = make_png([0, 0, 0, 255]);

        let same = compute_yiq_visual_drift(&white, &white, 0.1).expect("same drift");
        assert_eq!(same.diff_pixels, 0);
        assert_eq!(same.diff_ratio, 0.0);
        assert!(!same.size_mismatch);

        let diff = compute_yiq_visual_drift(&white, &black, 0.1).expect("black vs white drift");
        assert_eq!(diff.diff_pixels, 16);
        assert_eq!(diff.total_pixels, 16);
        assert_eq!(diff.diff_ratio, 1.0);
    }

    #[test]
    fn bug_screenshot_filename_and_html_report_are_xss_and_traversal_safe() {
        let fname = sanitize_bug_filename(0, "https://app.test/../../admin?token=supersecret#frag");
        assert_eq!(fname, "bug-001-admin.webp");
        assert!(!fname.contains(".."));
        assert!(!fname.contains("supersecret"));
        assert!(is_safe_bug_rel_path(&format!("bugs/{fname}")));
        assert!(!is_safe_bug_rel_path("bugs/../../etc/passwd.webp"));
        assert!(!is_safe_bug_rel_path("javascript:alert(1)"));

        let report = ExploreReport {
            start_url: "https://app.test".to_string(),
            pages_visited: 1,
            total_bugs: 1,
            bugs_by_kind: BTreeMap::from([("security".to_string(), 1)]),
            pages: vec![ExploredPage {
                url: "https://app.test/login".to_string(),
                depth: 0,
                title: "<script>alert(1)</script>".to_string(),
                links_discovered: 0,
                bugs: vec![ExploreBug {
                    kind: ExploreBugKind::Security,
                    severity: "high".to_string(),
                    message: "Password over HTTP".to_string(),
                    detail: None,
                }],
                bug_screenshot: Some(format!("bugs/{fname}")),
            }],
            engines: vec!["chromium".to_string(), "webkit".to_string()],
            visual_drifts: vec![EngineVisualDrift {
                url: "https://app.test/login".to_string(),
                baseline_engine: "chromium".to_string(),
                compare_engine: "webkit".to_string(),
                diff_pixels: 120,
                total_pixels: 1000,
                diff_ratio: 0.12,
                size_mismatch: false,
            }],
            warnings: Vec::new(),
            emitted_tests_path: None,
            report_dir: None,
        };
        let html = render_html_report(&report);
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(!html.contains("innerHTML"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("bugs/bug-001-admin.webp"));
        assert!(html.contains("Cross-Engine YIQ Visual Drift"));
        assert!(html.contains("12.00%"));
        assert!(html.contains("Content-Security-Policy"));
        assert!(AUDIT_PROBE_EXPRESSION.contains("() => window.localStorage"));
        assert!(AUDIT_PROBE_EXPRESSION.contains("() => window.sessionStorage"));
    }

    #[test]
    fn write_file_0600_is_atomic_enforces_mode_and_rejects_symlinks() {
        let dir = std::env::temp_dir().join(format!("pr-explore-0600-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");

        let regular = dir.join("bug-001-home.webp");
        write_file_0600(&regular, b"RIFFdemo").expect("write regular");
        assert_eq!(fs::read(&regular).expect("read back"), b"RIFFdemo");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&regular).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            let victim = dir.join("victim.txt");
            fs::write(&victim, b"keep").expect("write victim");
            let link = dir.join("bug-002-link.webp");
            std::os::unix::fs::symlink(&victim, &link).expect("create symlink");
            assert!(write_file_0600(&link, b"overwrite").is_err());
            assert_eq!(fs::read(&victim).expect("victim intact"), b"keep");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
