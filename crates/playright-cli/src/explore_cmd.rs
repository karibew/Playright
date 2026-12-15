//! Autonomous Exploratory Bug Hunter (`playright explore <url>`).
//!
//! Performs a same-origin BFS crawl on the warm `playrightd` daemon, detecting
//! console errors, HTTP >= 400 / failed network requests, broken images,
//! horizontal overflow, and accessibility basics, then writes a structured JSON +
//! self-contained HTML report and optionally emits a deterministic `@crewkit/playright`
//! smoke `.spec.ts` suite.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};
use playright_daemon::config::RuntimePaths;
use playright_protocol::{
    Command, EngineKind, EvalOpts, OpenOpts, ResponsePayload, ResponseStatus, TelemetryEventKind,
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
    pub timeout_ms: Option<u64>,
    pub json: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ExploreBugKind {
    ConsoleError,
    NetworkError,
    BrokenImage,
    HorizontalOverflow,
    Accessibility,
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExploreReport {
    pub start_url: String,
    pub pages_visited: usize,
    pub total_bugs: usize,
    pub bugs_by_kind: BTreeMap<String, usize>,
    pub pages: Vec<ExploredPage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emitted_tests_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_dir: Option<String>,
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
        rows.push_str(&format!(
            "<tr><td>{}</td><td><code>{}</code></td><td>{}</td><td>{}</td></tr>\n",
            p.depth,
            html_escape(&p.url),
            html_escape(&p.title),
            bug_list
        ));
    }

    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<title>PlayRight Explore Report</title>
<style>
  body {{ background:#060911; color:#E2E8F0; font-family:ui-sans-serif,-apple-system,sans-serif; margin:32px; }}
  h1 {{ color:#F8FAFC; margin:0 0 8px; }}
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
</style>
</head>
<body>
  <h1>PlayRight Explore Report</h1>
  <div class="meta">Start: {} · Pages visited: {} · Total bugs: {}</div>
  <table>
    <thead><tr><th>Depth</th><th>URL</th><th>Title</th><th>Findings</th></tr></thead>
    <tbody>{}</tbody>
  </table>
</body>
</html>
"#,
        html_escape(&report.start_url),
        report.pages_visited,
        report.total_bugs,
        rows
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

pub async fn run_explore_command(paths: &RuntimePaths, opts: ExploreOpts) -> Result<i32> {
    let start_url = validate_http_url(&opts.url)?;
    if !opts.allow_destructive && is_destructive_url(&start_url) {
        anyhow::bail!(
            "starting URL looks destructive (`{}`); pass --allow-destructive to crawl it explicitly",
            redact_url_secrets(&start_url)
        );
    }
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
    let mut auth_attached = false;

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
                    engine: opts.engine,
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
        }];
        let spec = render_emitted_smoke_spec("http://localhost:3000", &pages);
        assert!(spec.contains("await page.goto(\"http://localhost:3000/pricing\");"));
        assert!(spec.contains("await expect(page).toHaveTitle(\"Evil \\\\'\\nTitle\");"));
    }
}
