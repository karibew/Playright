//! Self-healing locator ranking, failure-capsule persistence, and `playright fix` CLI (#129).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};

use crate::test_runner::{NearMatchMeta, TestResultEvent};

pub(crate) const DEFAULT_HEAL_FILE: &str = "test-results/.playright-heal.json";
pub(crate) const HEAL_FILENAME: &str = ".playright-heal.json";
pub(crate) const HEAL_SCHEMA_VERSION: u32 = 1;
pub(crate) const DEFAULT_MIN_CONFIDENCE: f64 = 0.75;

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct HealSuggestion {
    #[serde(alias = "locatorExpr")]
    pub(crate) locator_expr: String,
    pub(crate) confidence: f64,
    pub(crate) reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "testId")]
    pub(crate) test_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct HealEntry {
    pub(crate) file: String,
    pub(crate) line: u32,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "testTitle")]
    pub(crate) test_title: Option<String>,
    #[serde(alias = "originalLocator")]
    pub(crate) original_locator: String,
    pub(crate) suggestions: Vec<HealSuggestion>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct HealReport {
    #[serde(default = "default_schema_version", alias = "schemaVersion")]
    pub(crate) schema_version: u32,
    #[serde(default)]
    pub(crate) entries: Vec<HealEntry>,
}

fn default_schema_version() -> u32 {
    HEAL_SCHEMA_VERSION
}

#[derive(Debug, Clone)]
pub(crate) struct FixCmdOpts {
    pub(crate) path: Option<String>,
    pub(crate) apply: bool,
    pub(crate) dry_run: bool,
    pub(crate) min_confidence: f64,
    pub(crate) json: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct FixItemOutput {
    file: String,
    line: u32,
    status: String,
    original_locator: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    suggested_locator: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    confidence: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    before_line: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    after_line: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    skip_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct FixSummaryOutput {
    report_path: String,
    applied: bool,
    min_confidence: f64,
    total_entries: usize,
    matched: usize,
    applied_count: usize,
    skipped_count: usize,
    fixes: Vec<FixItemOutput>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OriginalLocatorKind {
    Role { role: String, name: Option<String> },
    TestId(String),
    Text(String),
    Label(String),
    Placeholder(String),
    AltText(String),
    Title(String),
    Css(String),
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LineMatch {
    Unique {
        start: usize,
        end: usize,
        uses_double_quotes: bool,
    },
    Ambiguous,
    NotFound,
}

/// Enriches failed `TestResultEvent`s in place with ranked locator healing suggestions
/// computed from each failure's `locator` and captured `near_matches`.
pub(crate) fn enrich_test_results(results: &mut [TestResultEvent]) {
    for r in results.iter_mut() {
        if r.status != "failed" {
            continue;
        }
        let Some(ref locator) = r.locator else {
            continue;
        };
        let Some(ref near) = r.near_matches else {
            continue;
        };
        if near.is_empty() {
            continue;
        }
        let ranked = rank_suggestions(locator, near);
        if !ranked.is_empty() {
            r.heal_suggestions = ranked;
        }
    }
}

/// Builds a `HealReport` from test results (deduplicating identical `(file, line, original_locator)`
/// entries by keeping the highest top confidence).
pub(crate) fn build_heal_report(results: &[TestResultEvent]) -> HealReport {
    let mut dedup: BTreeMap<(String, u32, String), HealEntry> = BTreeMap::new();

    for r in results {
        if r.status != "failed" {
            continue;
        }
        let Some(ref original_locator) = r.locator else {
            continue;
        };
        let suggestions = if !r.heal_suggestions.is_empty() {
            r.heal_suggestions.clone()
        } else if let Some(ref near) = r.near_matches {
            rank_suggestions(original_locator, near)
        } else {
            Vec::new()
        };
        if suggestions.is_empty() {
            continue;
        }
        let (file, line) = parse_error_location(r.error_location.as_deref(), &r.file, r.line);
        let key = (file.clone(), line, original_locator.clone());
        let top_conf = suggestions.first().map_or(0.0, |s| s.confidence);
        let replace = match dedup.get(&key) {
            Some(existing) => {
                let prev_conf = existing.suggestions.first().map_or(0.0, |s| s.confidence);
                top_conf > prev_conf
            }
            None => true,
        };
        if replace {
            let title = if r.title_path.is_empty() {
                (!r.title.is_empty()).then(|| crate::format::redact_url_secrets(&r.title))
            } else {
                Some(crate::format::redact_url_secrets(&r.title_path.join(" > ")))
            };
            let redacted_suggestions: Vec<HealSuggestion> = suggestions
                .into_iter()
                .map(redact_suggestion)
                .collect();
            dedup.insert(
                key,
                HealEntry {
                    file,
                    line,
                    test_title: title,
                    original_locator: crate::format::redact_url_secrets(original_locator),
                    suggestions: redacted_suggestions,
                },
            );
        }
    }

    HealReport {
        schema_version: HEAL_SCHEMA_VERSION,
        entries: dedup.into_values().collect(),
    }
}

/// Persists `test-results/.playright-heal.json` atomically after a test run.
pub(crate) fn save_heal_report(results_dir: &Path, results: &[TestResultEvent]) {
    let report = build_heal_report(results);
    let path = results_dir.join(HEAL_FILENAME);
    if let Ok(json) = serde_json::to_string_pretty(&report) {
        let _ = write_atomic(&path, json.as_bytes());
    }
}

/// Computes ranked self-healing locator suggestions from a failed locator expression and
/// captured ARIA/DOM near-matches.
pub(crate) fn rank_suggestions(
    original_locator: &str,
    near_matches: &[NearMatchMeta],
) -> Vec<HealSuggestion> {
    if near_matches.is_empty() {
        return Vec::new();
    }
    let (chain_prefix, tail) = split_chained_locator(original_locator.trim());
    let parsed = parse_original_locator(tail);
    if chain_prefix.is_some() && matches!(parsed, OriginalLocatorKind::Other(_)) {
        // Avoid replacing chained modifiers like `.first()`/`.filter(...)` with an unscoped locator.
        return Vec::new();
    }
    let orig_norm = normalize_locator_for_cmp(original_locator);

    let mut ranked: Vec<HealSuggestion> = Vec::new();
    for m in near_matches {
        if let Some(mut suggestion) = score_near_match(&parsed, m) {
            if let Some(prefix) = chain_prefix {
                suggestion.locator_expr = format!("{prefix}.{}", suggestion.locator_expr);
            }
            if normalize_locator_for_cmp(&suggestion.locator_expr) == orig_norm {
                continue;
            }
            ranked.push(suggestion);
        }
    }

    ranked.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then_with(|| a.locator_expr.cmp(&b.locator_expr))
    });

    let mut seen: HashSet<String> = HashSet::new();
    ranked.retain(|s| seen.insert(s.locator_expr.clone()));
    ranked.into_iter().map(redact_suggestion).collect()
}

fn redact_suggestion(s: HealSuggestion) -> HealSuggestion {
    HealSuggestion {
        locator_expr: crate::format::redact_url_secrets(&s.locator_expr),
        confidence: s.confidence,
        reason: crate::format::redact_url_secrets(&s.reason),
        role: s.role,
        name: s.name.map(|n| crate::format::redact_url_secrets(&n)),
        test_id: s.test_id.map(|t| crate::format::redact_url_secrets(&t)),
    }
}

fn score_near_match(parsed: &OriginalLocatorKind, m: &NearMatchMeta) -> Option<HealSuggestion> {
    let role_opt = (!m.role.trim().is_empty()).then(|| m.role.clone());
    let name_opt = (!m.name.trim().is_empty()).then(|| m.name.clone());
    let test_id_opt = m
        .test_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    match parsed {
        OriginalLocatorKind::Role { role, name } => {
            let same_role = m.role.eq_ignore_ascii_case(role);
            let expr = format_role_expr(&m.role, name_opt.as_deref());
            let (confidence, reason) = match (name.as_deref(), name_opt.as_deref()) {
                (Some(orig_name), Some(cand_name)) => {
                    let sim = string_similarity(orig_name, cand_name);
                    if same_role {
                        let conf = if sim >= 0.65 {
                            (0.76 + 0.22 * sim).clamp(0.76, 0.98)
                        } else {
                            (0.35 + 0.58 * sim).clamp(0.35, 0.72)
                        };
                        (
                            conf,
                            format!(
                                "same role '{}' with similar accessible name ('{orig_name}' -> '{cand_name}')",
                                m.role
                            ),
                        )
                    } else {
                        let conf = if sim >= 0.65 {
                            (0.55 + 0.30 * sim).clamp(0.55, 0.85)
                        } else {
                            (0.25 + 0.45 * sim).clamp(0.25, 0.54)
                        };
                        (
                            conf,
                            format!(
                                "similar accessible name ('{orig_name}' -> '{cand_name}') with role '{}'",
                                m.role
                            ),
                        )
                    }
                }
                (None, Some(cand_name)) => {
                    let conf = if same_role { 0.60 } else { 0.40 };
                    (
                        conf,
                        format!("matching role '{}' with accessible name '{cand_name}'", m.role),
                    )
                }
                (_, None) => {
                    if same_role {
                        (0.50, format!("same role '{}'", m.role))
                    } else {
                        return None;
                    }
                }
            };
            Some(HealSuggestion {
                locator_expr: expr,
                confidence: round_confidence(confidence),
                reason,
                role: role_opt,
                name: name_opt,
                test_id: test_id_opt,
            })
        }
        OriginalLocatorKind::TestId(orig_id) => {
            if let Some(ref tid) = test_id_opt {
                let sim = string_similarity(orig_id, tid);
                let conf = if sim >= 0.65 {
                    (0.68 + 0.30 * sim).clamp(0.75, 0.98)
                } else {
                    (0.30 + 0.65 * sim).clamp(0.30, 0.72)
                };
                return Some(HealSuggestion {
                    locator_expr: format!("getByTestId({})", js_single_quoted(tid)),
                    confidence: round_confidence(conf),
                    reason: format!("similar data-testid ('{orig_id}' -> '{tid}')"),
                    role: role_opt,
                    name: name_opt,
                    test_id: test_id_opt,
                });
            }
            let cand_name = name_opt.as_deref()?;
            let sim = string_similarity(orig_id, cand_name);
            let conf = if sim >= 0.65 {
                (0.62 + 0.30 * sim).clamp(0.75, 0.92)
            } else {
                (0.25 + 0.65 * sim).clamp(0.25, 0.68)
            };
            Some(HealSuggestion {
                locator_expr: format_role_expr(&m.role, Some(cand_name)),
                confidence: round_confidence(conf),
                reason: format!(
                    "matching element [role={}] '{cand_name}' for test id '{orig_id}'",
                    m.role
                ),
                role: role_opt,
                name: name_opt,
                test_id: None,
            })
        }
        OriginalLocatorKind::Text(orig_text) => {
            let cand_name = name_opt.as_deref()?;
            let sim = string_similarity(orig_text, cand_name);
            let conf = if sim >= 0.65 {
                (0.65 + 0.32 * sim).clamp(0.75, 0.97)
            } else {
                (0.30 + 0.65 * sim).clamp(0.30, 0.72)
            };
            Some(HealSuggestion {
                locator_expr: format!("getByText({})", js_single_quoted(cand_name)),
                confidence: round_confidence(conf),
                reason: format!("similar visible text ('{orig_text}' -> '{cand_name}')"),
                role: role_opt,
                name: name_opt,
                test_id: test_id_opt,
            })
        }
        OriginalLocatorKind::Label(orig_label) => {
            let cand_name = name_opt.as_deref()?;
            let sim = string_similarity(orig_label, cand_name);
            let conf = if sim >= 0.65 {
                (0.65 + 0.32 * sim).clamp(0.75, 0.97)
            } else {
                (0.30 + 0.65 * sim).clamp(0.30, 0.72)
            };
            Some(HealSuggestion {
                locator_expr: format!("getByLabel({})", js_single_quoted(cand_name)),
                confidence: round_confidence(conf),
                reason: format!("similar label ('{orig_label}' -> '{cand_name}')"),
                role: role_opt,
                name: name_opt,
                test_id: test_id_opt,
            })
        }
        OriginalLocatorKind::Placeholder(orig_ph) => {
            if let Some(ph) = m
                .placeholder
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let sim = string_similarity(orig_ph, ph);
                let conf = if sim >= 0.65 {
                    (0.65 + 0.32 * sim).clamp(0.75, 0.97)
                } else {
                    (0.30 + 0.65 * sim).clamp(0.30, 0.72)
                };
                return Some(HealSuggestion {
                    locator_expr: format!("getByPlaceholder({})", js_single_quoted(ph)),
                    confidence: round_confidence(conf),
                    reason: format!("similar placeholder ('{orig_ph}' -> '{ph}')"),
                    role: role_opt,
                    name: name_opt,
                    test_id: test_id_opt,
                });
            }
            let cand_name = name_opt.as_deref()?;
            let sim = string_similarity(orig_ph, cand_name);
            let conf = if sim >= 0.65 {
                (0.62 + 0.30 * sim).clamp(0.75, 0.90)
            } else {
                (0.25 + 0.65 * sim).clamp(0.25, 0.68)
            };
            Some(HealSuggestion {
                locator_expr: format_role_expr(&m.role, Some(cand_name)),
                confidence: round_confidence(conf),
                reason: format!(
                    "matching control [role={}] '{cand_name}' for placeholder '{orig_ph}'",
                    m.role
                ),
                role: role_opt,
                name: name_opt,
                test_id: test_id_opt,
            })
        }
        OriginalLocatorKind::AltText(orig)
        | OriginalLocatorKind::Title(orig)
        | OriginalLocatorKind::Css(orig)
        | OriginalLocatorKind::Other(orig) => {
            let cleaned = clean_selector_for_similarity(orig);
            let tid_sim = test_id_opt
                .as_deref()
                .map(|t| string_similarity(&cleaned, t))
                .unwrap_or(0.0);
            let name_sim = name_opt
                .as_deref()
                .map(|n| string_similarity(&cleaned, n))
                .unwrap_or(0.0);

            if let Some(ref tid) = test_id_opt {
                if tid_sim >= name_sim && tid_sim > 0.0 {
                    let conf = if tid_sim >= 0.65 {
                        (0.62 + 0.33 * tid_sim).clamp(0.75, 0.96)
                    } else {
                        (0.28 + 0.65 * tid_sim).clamp(0.28, 0.70)
                    };
                    return Some(HealSuggestion {
                        locator_expr: format!("getByTestId({})", js_single_quoted(tid)),
                        confidence: round_confidence(conf),
                        reason: format!("matched data-testid '{tid}' for selector '{orig}'"),
                        role: role_opt,
                        name: name_opt,
                        test_id: test_id_opt,
                    });
                }
            }
            let cand_name = name_opt.as_deref()?;
            let conf = if name_sim >= 0.65 {
                (0.62 + 0.33 * name_sim).clamp(0.75, 0.95)
            } else {
                (0.28 + 0.65 * name_sim).clamp(0.28, 0.70)
            };
            Some(HealSuggestion {
                locator_expr: format_role_expr(&m.role, Some(cand_name)),
                confidence: round_confidence(conf),
                reason: format!(
                    "matched [role={}] '{cand_name}' for selector '{orig}'",
                    m.role
                ),
                role: role_opt,
                name: name_opt,
                test_id: test_id_opt,
            })
        }
    }
}

fn round_confidence(v: f64) -> f64 {
    ((v.clamp(0.0, 1.0)) * 100.0).round() / 100.0
}

fn format_role_expr(role: &str, name: Option<&str>) -> String {
    match name {
        Some(n) if !n.is_empty() => {
            format!(
                "getByRole({}, {{ name: {} }})",
                js_single_quoted(role),
                js_single_quoted(n)
            )
        }
        _ => format!("getByRole({})", js_single_quoted(role)),
    }
}

fn js_single_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

fn js_double_quoted(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

fn parse_original_locator(expr: &str) -> OriginalLocatorKind {
    // For chained locators like `locator('.modal').getByRole("button", { name: "Submit" })`,
    // inspect the final meaningful segment.
    let trimmed = expr.trim();
    if let Some(rest) = trimmed.strip_prefix("getByRole(") {
        if let Some(inner) = rest.strip_suffix(')') {
            let mut literals = extract_js_string_literals(inner);
            if !literals.is_empty() {
                let role = literals.remove(0);
                let name = if inner.contains("name") {
                    literals.into_iter().next()
                } else {
                    None
                };
                return OriginalLocatorKind::Role { role, name };
            }
        }
    }
    if let Some(val) = extract_single_arg(trimmed, "getByTestId(") {
        return OriginalLocatorKind::TestId(val);
    }
    if let Some(val) = extract_single_arg(trimmed, "getByText(") {
        return OriginalLocatorKind::Text(val);
    }
    if let Some(val) = extract_single_arg(trimmed, "getByLabel(") {
        return OriginalLocatorKind::Label(val);
    }
    if let Some(val) = extract_single_arg(trimmed, "getByPlaceholder(") {
        return OriginalLocatorKind::Placeholder(val);
    }
    if let Some(val) = extract_single_arg(trimmed, "getByAltText(") {
        return OriginalLocatorKind::AltText(val);
    }
    if let Some(val) = extract_single_arg(trimmed, "getByTitle(") {
        return OriginalLocatorKind::Title(val);
    }
    if let Some(val) = extract_single_arg(trimmed, "locator(") {
        return OriginalLocatorKind::Css(val);
    }
    OriginalLocatorKind::Other(trimmed.to_string())
}

fn extract_single_arg(expr: &str, prefix: &str) -> Option<String> {
    let rest = expr.strip_prefix(prefix)?;
    let inner = rest.strip_suffix(')')?;
    extract_js_string_literals(inner).into_iter().next()
}

/// Splits a chained locator expression like `locator('.modal').getByRole("button", { name: "Save" })`
/// at its last top-level `.` (outside parentheses, quotes, and regex literals).
fn split_chained_locator(expr: &str) -> (Option<&str>, &str) {
    let mut paren_depth: usize = 0;
    let mut quote: Option<char> = None;
    let mut in_regex = false;
    let mut in_regex_class = false;
    let mut escaped = false;
    let mut last_dot: Option<usize> = None;

    for (idx, ch) in expr.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        if in_regex {
            if ch == '\\' {
                escaped = true;
            } else if ch == '[' {
                in_regex_class = true;
            } else if ch == ']' {
                in_regex_class = false;
            } else if ch == '/' && !in_regex_class {
                in_regex = false;
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '/' => in_regex = true,
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            '.' if paren_depth == 0 => last_dot = Some(idx),
            _ => {}
        }
    }

    match last_dot {
        Some(dot) if dot > 0 && dot + 1 < expr.len() => (Some(&expr[..dot]), &expr[dot + 1..]),
        _ => (None, expr),
    }
}

fn extract_js_string_literals(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '/' {
            // Skip JS regex literal `/pattern/flags` without interpreting quotes inside it.
            let mut in_class = false;
            let mut escaped = false;
            for c in chars.by_ref() {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '[' {
                    in_class = true;
                } else if c == ']' {
                    in_class = false;
                } else if c == '/' && !in_class {
                    break;
                }
            }
            while chars.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
                chars.next();
            }
        } else if ch == '\'' || ch == '"' {
            let quote = ch;
            let mut val = String::new();
            let mut escaped = false;
            for c in chars.by_ref() {
                if escaped {
                    match c {
                        'n' => val.push('\n'),
                        'r' => val.push('\r'),
                        't' => val.push('\t'),
                        other => val.push(other),
                    }
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == quote {
                    break;
                } else {
                    val.push(c);
                }
            }
            out.push(val);
        }
    }
    out
}

fn clean_selector_for_similarity(raw: &str) -> String {
    // Extract readable identifier words from CSS selectors like `#old-submit`,
    // `[data-testid="old-id"]`, or `[data-testid='old-id']`.
    let trimmed = raw.trim();
    for (open, close) in [("=\"", '"'), ("='", '\'')] {
        if let Some(start) = trimmed.find(open) {
            let rest = &trimmed[start + open.len()..];
            if let Some(end) = rest.find(close) {
                return rest[..end].to_string();
            }
        }
    }
    trimmed
        .trim_start_matches('#')
        .trim_start_matches('.')
        .to_string()
}

fn normalize_locator_for_cmp(expr: &str) -> String {
    convert_js_quotes(expr.trim(), '\'')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Converts top-level JS string literals in a locator expression to use `target_quote` (`'` or `"`),
/// preserving `/.../` regex literals verbatim.
fn convert_js_quotes(expr: &str, target_quote: char) -> String {
    let mut out = String::with_capacity(expr.len());
    let mut chars = expr.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '/' {
            out.push(ch);
            let mut in_class = false;
            let mut escaped = false;
            for c in chars.by_ref() {
                out.push(c);
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '[' {
                    in_class = true;
                } else if c == ']' {
                    in_class = false;
                } else if c == '/' && !in_class {
                    break;
                }
            }
            while let Some(&flag) = chars.peek() {
                if flag.is_ascii_alphabetic() {
                    out.push(flag);
                    chars.next();
                } else {
                    break;
                }
            }
        } else if ch == '\'' || ch == '"' {
            let quote = ch;
            let mut val = String::new();
            let mut escaped = false;
            for c in chars.by_ref() {
                if escaped {
                    match c {
                        'n' => val.push('\n'),
                        'r' => val.push('\r'),
                        't' => val.push('\t'),
                        other => val.push(other),
                    }
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == quote {
                    break;
                } else {
                    val.push(c);
                }
            }
            if target_quote == '"' {
                out.push_str(&js_double_quoted(&val));
            } else {
                out.push_str(&js_single_quoted(&val));
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn is_word_prefix(shorter: &str, longer: &str) -> bool {
    let Some(rest) = longer.strip_prefix(shorter) else {
        return false;
    };
    rest.is_empty() || rest.chars().next().is_some_and(|c| !c.is_alphanumeric())
}

fn string_similarity(a: &str, b: &str) -> f64 {
    let a_l = a.trim().to_lowercase();
    let b_l = b.trim().to_lowercase();
    if a_l.is_empty() || b_l.is_empty() {
        return 0.0;
    }
    if a_l == b_l {
        return 1.0;
    }

    let a_chars: Vec<char> = a_l.chars().collect();
    let b_chars: Vec<char> = b_l.chars().collect();
    let max_len = a_chars.len().max(b_chars.len()) as f64;
    let dist = levenshtein(&a_chars, &b_chars) as f64;
    let lev_sim = (1.0 - dist / max_len).max(0.0);

    let a_tokens: HashSet<&str> = a_l
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let b_tokens: HashSet<&str> = b_l
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let union = a_tokens.union(&b_tokens).count();
    let tok_sim = if union == 0 {
        0.0
    } else {
        a_tokens.intersection(&b_tokens).count() as f64 / union as f64
    };

    let min_len = a_chars.len().min(b_chars.len());
    let (shorter, longer) = if a_l.len() <= b_l.len() {
        (a_l.as_str(), b_l.as_str())
    } else {
        (b_l.as_str(), a_l.as_str())
    };
    let sub_sim = if min_len >= 3 && is_word_prefix(shorter, longer) {
        0.55 + 0.45 * (min_len as f64 / max_len)
    } else {
        0.0
    };

    lev_sim.max(tok_sim).max(sub_sim)
}

fn levenshtein(a: &[char], b: &[char]) -> usize {
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

/// Parses `file:line:column` or `file:line` into `(file, line)`, falling back to
/// `(fallback_file, fallback_line)` when absent or malformed.
pub(crate) fn parse_error_location(
    error_location: Option<&str>,
    fallback_file: &str,
    fallback_line: u32,
) -> (String, u32) {
    let Some(raw) = error_location.map(str::trim).filter(|s| !s.is_empty()) else {
        return (fallback_file.to_string(), fallback_line);
    };
    if let Some((prefix, last)) = raw.rsplit_once(':') {
        if let Ok(last_num) = last.parse::<u32>() {
            if let Some((file_part, prev)) = prefix.rsplit_once(':') {
                if let Ok(line_num) = prev.parse::<u32>() {
                    return (file_part.to_string(), line_num);
                }
            }
            return (prefix.to_string(), last_num);
        }
    }
    (fallback_file.to_string(), fallback_line)
}

fn find_locator_span_on_line(line: &str, original_locator: &str) -> LineMatch {
    let mut candidates: Vec<(String, bool)> = Vec::new();
    let mut push_unique = |s: String, double_q: bool| {
        if !s.is_empty() && !candidates.iter().any(|(existing, _)| existing == &s) {
            candidates.push((s, double_q));
        }
    };

    let raw = original_locator.trim();
    let raw_uses_double = raw.contains('"') && !raw.contains('\'');
    push_unique(raw.to_string(), raw_uses_double);

    let single = convert_js_quotes(raw, '\'');
    push_unique(single.clone(), false);

    let double = convert_js_quotes(raw, '"');
    push_unique(double.clone(), true);

    // Also match `{name: ...}` without inner spaces around braces.
    let compact_single = single.replace("{ ", "{").replace(" }", "}");
    push_unique(compact_single, false);
    let compact_double = double.replace("{ ", "{").replace(" }", "}");
    push_unique(compact_double, true);

    for (cand, uses_double_quotes) in candidates {
        let mut matches = line.match_indices(&cand);
        if let Some((start, matched)) = matches.next() {
            if matches.next().is_some() {
                return LineMatch::Ambiguous;
            }
            return LineMatch::Unique {
                start,
                end: start + matched.len(),
                uses_double_quotes,
            };
        }
    }
    LineMatch::NotFound
}

fn resolve_report_and_filter(
    cwd: &Path,
    path_arg: Option<&str>,
) -> anyhow::Result<(PathBuf, Option<PathBuf>)> {
    let default_report = cwd.join(DEFAULT_HEAL_FILE);
    let Some(raw) = path_arg else {
        return Ok((default_report, None));
    };
    let candidate = {
        let p = PathBuf::from(raw);
        if p.is_absolute() {
            p
        } else {
            cwd.join(p)
        }
    };

    if candidate.is_dir() {
        let direct = candidate.join(HEAL_FILENAME);
        if direct.is_file() {
            return Ok((direct, None));
        }
        let nested = candidate.join(DEFAULT_HEAL_FILE);
        if nested.is_file() {
            return Ok((nested, None));
        }
        return Ok((default_report, Some(candidate)));
    }

    if candidate
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("json"))
    {
        return Ok((candidate, None));
    }

    // Treat non-JSON file path as a spec file filter against the default heal report.
    Ok((default_report, Some(candidate)))
}

fn load_heal_report(report_path: &Path) -> anyhow::Result<HealReport> {
    let raw = fs::read_to_string(report_path).with_context(|| {
        format!(
            "failed to read healing report at {} (run `playright test` first or pass an explicit JSON report path)",
            report_path.display()
        )
    })?;
    if let Ok(report) = serde_json::from_str::<HealReport>(&raw) {
        if !report.entries.is_empty() || raw.contains("\"entries\"") {
            return Ok(report);
        }
    }
    // Also accept a `playright test --json` report containing `{ "tests": [...] }`.
    #[derive(Deserialize)]
    struct JsonTestReport {
        tests: Vec<TestResultEvent>,
    }
    if let Ok(json_report) = serde_json::from_str::<JsonTestReport>(&raw) {
        return Ok(build_heal_report(&json_report.tests));
    }
    bail!(
        "could not parse {} as a PlayRight heal report or JSON test report",
        report_path.display()
    );
}

fn matches_filter(entry_file: &Path, filter: &Path) -> bool {
    let entry_canon = fs::canonicalize(entry_file).unwrap_or_else(|_| entry_file.to_path_buf());
    let filter_canon = fs::canonicalize(filter).unwrap_or_else(|_| filter.to_path_buf());
    if filter_canon.is_dir() {
        entry_canon.starts_with(&filter_canon)
    } else {
        entry_canon == filter_canon
    }
}

fn split_lines_preserving_style(content: &str) -> (Vec<String>, &'static str, bool) {
    let eol = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let trailing_newline = content.ends_with('\n');
    let lines: Vec<String> = content
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect();
    // If content ended with '\n', split('\n') produces a trailing empty element.
    let lines = if trailing_newline && lines.last().is_some_and(String::is_empty) {
        lines[..lines.len() - 1].to_vec()
    } else {
        lines
    };
    (lines, eol, trailing_newline)
}

fn join_lines_preserving_style(lines: &[String], eol: &str, trailing_newline: bool) -> String {
    let mut out = lines.join(eol);
    if trailing_newline {
        out.push_str(eol);
    }
    out
}

fn write_atomic(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp_path = parent.join(format!(
        ".{file_name}.playright-{}-{seq}.tmp",
        std::process::id()
    ));
    let orig_perms = fs::metadata(path).ok().map(|m| m.permissions());
    let write_res = (|| -> anyhow::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        f.write_all(contents)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Some(perms) = orig_perms {
        let _ = fs::set_permissions(&tmp_path, perms);
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

/// Runs `playright fix [path] [--apply] [--dry-run] [--min-confidence <0.0..1.0>] [--json]`.
pub(crate) fn run_fix_command(opts: FixCmdOpts) -> anyhow::Result<()> {
    if !opts.min_confidence.is_finite() || !(0.0..=1.0).contains(&opts.min_confidence) {
        bail!(
            "--min-confidence must be between 0.0 and 1.0 (got {})",
            opts.min_confidence
        );
    }
    let should_apply = opts.apply && !opts.dry_run;
    let cwd = std::env::current_dir()?;
    let cwd_canon = fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
    let (report_path, filter_path) = resolve_report_and_filter(&cwd, opts.path.as_deref())?;
    let report = load_heal_report(&report_path)?;

    let entries: Vec<HealEntry> = report
        .entries
        .into_iter()
        .filter(|e| {
            let Some(ref filt) = filter_path else {
                return true;
            };
            let entry_path = resolve_entry_file(&cwd, &e.file);
            matches_filter(&entry_path, filt)
        })
        .collect();

    let mut file_cache: BTreeMap<PathBuf, (Vec<String>, &'static str, bool)> = BTreeMap::new();
    let mut dirty_files: HashSet<PathBuf> = HashSet::new();
    let mut fixes: Vec<FixItemOutput> = Vec::new();
    let mut matched = 0usize;
    let mut applied_count = 0usize;
    let mut skipped_count = 0usize;

    for entry in &entries {
        let best = entry
            .suggestions
            .iter()
            .filter(|s| s.confidence >= opts.min_confidence)
            .max_by(|a, b| a.confidence.total_cmp(&b.confidence));

        let Some(suggestion) = best else {
            skipped_count += 1;
            let best_seen = entry.suggestions.first().map(|s| s.confidence);
            let skip_reason = match best_seen {
                Some(c) => format!(
                    "top suggestion confidence {:.0}% is below --min-confidence {:.0}%",
                    c * 100.0,
                    opts.min_confidence * 100.0
                ),
                None => "no healing suggestions recorded".to_string(),
            };
            fixes.push(FixItemOutput {
                file: entry.file.clone(),
                line: entry.line,
                status: "skipped".to_string(),
                original_locator: entry.original_locator.clone(),
                suggested_locator: entry.suggestions.first().map(|s| s.locator_expr.clone()),
                confidence: best_seen,
                reason: entry.suggestions.first().map(|s| s.reason.clone()),
                before_line: None,
                after_line: None,
                skip_reason: Some(skip_reason),
            });
            continue;
        };

        if suggestion.locator_expr.contains("[REDACTED]") {
            skipped_count += 1;
            fixes.push(FixItemOutput {
                file: entry.file.clone(),
                line: entry.line,
                status: "skipped".to_string(),
                original_locator: entry.original_locator.clone(),
                suggested_locator: Some(suggestion.locator_expr.clone()),
                confidence: Some(suggestion.confidence),
                reason: Some(suggestion.reason.clone()),
                before_line: None,
                after_line: None,
                skip_reason: Some(
                    "refusing to apply suggestion containing redacted secret placeholder"
                        .to_string(),
                ),
            });
            continue;
        }

        if let (Some(orig_prefix), _) = split_chained_locator(entry.original_locator.trim()) {
            let sugg_prefix = split_chained_locator(suggestion.locator_expr.trim()).0;
            if sugg_prefix.map(normalize_locator_for_cmp)
                != Some(normalize_locator_for_cmp(orig_prefix))
            {
                skipped_count += 1;
                fixes.push(FixItemOutput {
                    file: entry.file.clone(),
                    line: entry.line,
                    status: "skipped".to_string(),
                    original_locator: entry.original_locator.clone(),
                    suggested_locator: Some(suggestion.locator_expr.clone()),
                    confidence: Some(suggestion.confidence),
                    reason: Some(suggestion.reason.clone()),
                    before_line: None,
                    after_line: None,
                    skip_reason: Some(
                        "refusing to replace chained locator with unscoped suggestion".to_string(),
                    ),
                });
                continue;
            }
        }

        let resolved_file = match validate_workspace_spec_path(&cwd_canon, &entry.file) {
            Ok(p) => p,
            Err(skip_reason) => {
                skipped_count += 1;
                fixes.push(FixItemOutput {
                    file: entry.file.clone(),
                    line: entry.line,
                    status: "skipped".to_string(),
                    original_locator: entry.original_locator.clone(),
                    suggested_locator: Some(suggestion.locator_expr.clone()),
                    confidence: Some(suggestion.confidence),
                    reason: Some(suggestion.reason.clone()),
                    before_line: None,
                    after_line: None,
                    skip_reason: Some(skip_reason),
                });
                continue;
            }
        };
        if !file_cache.contains_key(&resolved_file) {
            match fs::read_to_string(&resolved_file) {
                Ok(content) => {
                    file_cache.insert(resolved_file.clone(), split_lines_preserving_style(&content));
                }
                Err(err) => {
                    skipped_count += 1;
                    fixes.push(FixItemOutput {
                        file: entry.file.clone(),
                        line: entry.line,
                        status: "skipped".to_string(),
                        original_locator: entry.original_locator.clone(),
                        suggested_locator: Some(suggestion.locator_expr.clone()),
                        confidence: Some(suggestion.confidence),
                        reason: Some(suggestion.reason.clone()),
                        before_line: None,
                        after_line: None,
                        skip_reason: Some(format!("could not read spec file: {err}")),
                    });
                    continue;
                }
            }
        }

        let (lines, _, _) = file_cache
            .get_mut(&resolved_file)
            .expect("inserted into file_cache above");
        if entry.line == 0 || (entry.line as usize) > lines.len() {
            skipped_count += 1;
            fixes.push(FixItemOutput {
                file: entry.file.clone(),
                line: entry.line,
                status: "skipped".to_string(),
                original_locator: entry.original_locator.clone(),
                suggested_locator: Some(suggestion.locator_expr.clone()),
                confidence: Some(suggestion.confidence),
                reason: Some(suggestion.reason.clone()),
                before_line: None,
                after_line: None,
                skip_reason: Some(format!(
                    "line {} is out of range (file has {} lines)",
                    entry.line,
                    lines.len()
                )),
            });
            continue;
        }

        let line_idx = (entry.line - 1) as usize;
        let before_line = lines[line_idx].clone();
        match find_locator_span_on_line(&before_line, &entry.original_locator) {
            LineMatch::Unique {
                start,
                end,
                uses_double_quotes,
            } => {
                let replacement = if uses_double_quotes {
                    convert_js_quotes(&suggestion.locator_expr, '"')
                } else {
                    convert_js_quotes(&suggestion.locator_expr, '\'')
                };
                let mut after_line = String::with_capacity(
                    before_line.len() - (end - start) + replacement.len(),
                );
                after_line.push_str(&before_line[..start]);
                after_line.push_str(&replacement);
                after_line.push_str(&before_line[end..]);

                matched += 1;
                let status = if should_apply {
                    lines[line_idx] = after_line.clone();
                    dirty_files.insert(resolved_file.clone());
                    applied_count += 1;
                    "applied"
                } else {
                    "preview"
                };

                fixes.push(FixItemOutput {
                    file: entry.file.clone(),
                    line: entry.line,
                    status: status.to_string(),
                    original_locator: entry.original_locator.clone(),
                    suggested_locator: Some(replacement),
                    confidence: Some(suggestion.confidence),
                    reason: Some(suggestion.reason.clone()),
                    before_line: Some(before_line),
                    after_line: Some(after_line),
                    skip_reason: None,
                });
            }
            LineMatch::Ambiguous => {
                skipped_count += 1;
                fixes.push(FixItemOutput {
                    file: entry.file.clone(),
                    line: entry.line,
                    status: "skipped".to_string(),
                    original_locator: entry.original_locator.clone(),
                    suggested_locator: Some(suggestion.locator_expr.clone()),
                    confidence: Some(suggestion.confidence),
                    reason: Some(suggestion.reason.clone()),
                    before_line: Some(before_line),
                    after_line: None,
                    skip_reason: Some(format!(
                        "original locator appears multiple times on line {}; refusing ambiguous edit",
                        entry.line
                    )),
                });
            }
            LineMatch::NotFound => {
                skipped_count += 1;
                fixes.push(FixItemOutput {
                    file: entry.file.clone(),
                    line: entry.line,
                    status: "skipped".to_string(),
                    original_locator: entry.original_locator.clone(),
                    suggested_locator: Some(suggestion.locator_expr.clone()),
                    confidence: Some(suggestion.confidence),
                    reason: Some(suggestion.reason.clone()),
                    before_line: Some(before_line),
                    after_line: None,
                    skip_reason: Some(format!(
                        "original locator not found on line {} (file may have been edited)",
                        entry.line
                    )),
                });
            }
        }
    }

    if should_apply {
        for path in &dirty_files {
            if let Some((lines, eol, trailing_newline)) = file_cache.get(path) {
                let updated = join_lines_preserving_style(lines, eol, *trailing_newline);
                write_atomic(path, updated.as_bytes())
                    .with_context(|| format!("failed to write patched spec {}", path.display()))?;
            }
        }
    }

    let summary = FixSummaryOutput {
        report_path: report_path.to_string_lossy().to_string(),
        applied: should_apply,
        min_confidence: opts.min_confidence,
        total_entries: entries.len(),
        matched,
        applied_count,
        skipped_count,
        fixes,
    };

    if opts.json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        print_human_fix_summary(&summary, &cwd, dirty_files.len());
    }

    Ok(())
}

fn resolve_entry_file(cwd: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

/// Validates that `raw` points to a regular (non-symlink) file strictly inside `cwd_canon`,
/// preventing path traversal or symlink overwrite from crafted heal reports.
fn validate_workspace_spec_path(cwd_canon: &Path, raw: &str) -> Result<PathBuf, String> {
    let candidate = resolve_entry_file(cwd_canon, raw);
    let meta = fs::symlink_metadata(&candidate)
        .map_err(|err| format!("could not inspect spec file: {err}"))?;
    if meta.file_type().is_symlink() {
        return Err("refusing to modify symlinked file".to_string());
    }
    if !meta.file_type().is_file() {
        return Err("target path is not a regular file".to_string());
    }
    let canon = fs::canonicalize(&candidate)
        .map_err(|err| format!("could not resolve spec file path: {err}"))?;
    if !canon.starts_with(cwd_canon) {
        return Err("refusing to modify file outside workspace root".to_string());
    }
    Ok(canon)
}

fn display_rel_path(cwd: &Path, raw: &str) -> String {
    let p = Path::new(raw);
    p.strip_prefix(cwd)
        .map(|rel| rel.to_string_lossy().to_string())
        .unwrap_or_else(|_| raw.to_string())
}

fn print_human_fix_summary(summary: &FixSummaryOutput, cwd: &Path, files_modified: usize) {
    if summary.total_entries == 0 {
        println!(
            "No locator healing suggestions found in {}.",
            display_rel_path(cwd, &summary.report_path)
        );
        return;
    }

    for item in &summary.fixes {
        let rel = display_rel_path(cwd, &item.file);
        if item.status == "skipped" {
            println!(
                "SKIP  {rel}:{} — {}",
                item.line,
                item.skip_reason.as_deref().unwrap_or("skipped")
            );
            continue;
        }
        let pct = item.confidence.unwrap_or(0.0) * 100.0;
        let reason = item.reason.as_deref().unwrap_or("");
        println!("--- {rel}");
        println!("+++ {rel}");
        println!("@@ -{},1 +{},1 @@  (confidence: {pct:.0}% — {reason})", item.line, item.line);
        if let Some(ref before) = item.before_line {
            println!("-{before}");
        }
        if let Some(ref after) = item.after_line {
            println!("+{after}");
        }
        println!();
    }

    if summary.applied {
        println!(
            "Applied {} fix(es) across {} file(s){}.",
            summary.applied_count,
            files_modified,
            if summary.skipped_count > 0 {
                format!(" ({} skipped)", summary.skipped_count)
            } else {
                String::new()
            }
        );
    } else if summary.matched > 0 {
        println!(
            "{} fix(es) ready (dry-run){}. Run `playright fix --apply` to apply.",
            summary.matched,
            if summary.skipped_count > 0 {
                format!(", {} skipped", summary.skipped_count)
            } else {
                String::new()
            }
        );
    } else {
        println!(
            "No applicable fixes found ({} skipped; --min-confidence {:.0}%).",
            summary.skipped_count,
            summary.min_confidence * 100.0
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(ref_id: u32, role: &str, name: &str, test_id: Option<&str>) -> NearMatchMeta {
        NearMatchMeta {
            ref_id,
            role: role.to_string(),
            name: name.to_string(),
            test_id: test_id.map(str::to_string),
            placeholder: None,
        }
    }

    #[test]
    fn ranks_role_and_name_suggestions_above_different_role() {
        let matches = vec![
            near(1, "link", "Save changes", None),
            near(2, "button", "Save changes", Some("save-btn")),
            near(3, "button", "Cancel", None),
        ];
        let ranked = rank_suggestions("getByRole(\"button\", { name: \"Save\" })", &matches);
        assert!(!ranked.is_empty());
        assert_eq!(
            ranked[0].locator_expr,
            "getByRole('button', { name: 'Save changes' })"
        );
        assert!(ranked[0].confidence >= 0.85, "got {}", ranked[0].confidence);
        assert_eq!(ranked[0].role.as_deref(), Some("button"));
        assert_eq!(ranked[0].name.as_deref(), Some("Save changes"));
        assert_eq!(ranked[0].test_id.as_deref(), Some("save-btn"));
    }

    #[test]
    fn ranks_test_id_similarity_first_for_get_by_test_id() {
        let matches = vec![
            near(1, "button", "Continue", Some("checkout-submit-btn")),
            near(2, "button", "Cancel", Some("checkout-cancel-btn")),
        ];
        let ranked = rank_suggestions("getByTestId(\"checkout-submit\")", &matches);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].locator_expr, "getByTestId('checkout-submit-btn')");
        assert!(ranked[0].confidence >= 0.85, "got {}", ranked[0].confidence);
        assert!(ranked[0].confidence > ranked[1].confidence);
    }

    #[test]
    fn ranks_text_and_placeholder_suggestions() {
        let text_matches = vec![near(1, "button", "Sign in now", None)];
        let ranked_text = rank_suggestions("getByText(\"Sign in\")", &text_matches);
        assert_eq!(ranked_text[0].locator_expr, "getByText('Sign in now')");
        assert!(ranked_text[0].confidence >= 0.80);

        let ph_matches = vec![NearMatchMeta {
            ref_id: 2,
            role: "textbox".to_string(),
            name: "Work email".to_string(),
            test_id: None,
            placeholder: Some("Enter work email".to_string()),
        }];
        let ranked_ph = rank_suggestions("getByPlaceholder(\"Enter email\")", &ph_matches);
        assert_eq!(
            ranked_ph[0].locator_expr,
            "getByPlaceholder('Enter work email')"
        );
        assert!(ranked_ph[0].confidence >= 0.80);
    }

    #[test]
    fn parses_error_location_with_and_without_column() {
        assert_eq!(
            parse_error_location(Some("/repo/tests/app.spec.ts:42:17"), "/fallback.ts", 1),
            ("/repo/tests/app.spec.ts".to_string(), 42)
        );
        assert_eq!(
            parse_error_location(Some("/repo/tests/app.spec.ts:19"), "/fallback.ts", 1),
            ("/repo/tests/app.spec.ts".to_string(), 19)
        );
        assert_eq!(
            parse_error_location(None, "/fallback.ts", 7),
            ("/fallback.ts".to_string(), 7)
        );
    }

    #[test]
    fn matches_single_and_double_quoted_locators_safely_on_line() {
        let single_line = "  await page.getByRole('button', { name: 'Submit' }).click();";
        match find_locator_span_on_line(single_line, "getByRole(\"button\", { name: \"Submit\" })") {
            LineMatch::Unique {
                start,
                end,
                uses_double_quotes,
            } => {
                assert_eq!(&single_line[start..end], "getByRole('button', { name: 'Submit' })");
                assert!(!uses_double_quotes);
            }
            other => panic!("expected unique single-quote match, got {other:?}"),
        }

        let double_line = "  await page.getByTestId(\"old-id\").click();";
        match find_locator_span_on_line(double_line, "getByTestId('old-id')") {
            LineMatch::Unique {
                start,
                end,
                uses_double_quotes,
            } => {
                assert_eq!(&double_line[start..end], "getByTestId(\"old-id\")");
                assert!(uses_double_quotes);
            }
            other => panic!("expected unique double-quote match, got {other:?}"),
        }

        let edited_line = "  await page.getByRole('button', { name: 'Already Fixed' }).click();";
        assert_eq!(
            find_locator_span_on_line(edited_line, "getByRole('button', { name: 'Submit' })"),
            LineMatch::NotFound
        );

        let dup_line = "  page.getByText('Go').or(page.getByText('Go'));";
        assert_eq!(
            find_locator_span_on_line(dup_line, "getByText('Go')"),
            LineMatch::Ambiguous
        );
    }

    #[test]
    fn preserves_line_endings_when_splitting_and_joining() {
        let crlf = "line1\r\nline2\r\n";
        let (lines, eol, trailing) = split_lines_preserving_style(crlf);
        assert_eq!(lines, vec!["line1", "line2"]);
        assert_eq!(eol, "\r\n");
        assert!(trailing);
        assert_eq!(join_lines_preserving_style(&lines, eol, trailing), crlf);
    }

    #[test]
    fn redacts_url_secrets_in_heal_report_and_suggestions() {
        let matches = vec![near(
            1,
            "link",
            "Open https://alice:s3cr3t@api.example.com/cb?token=tok_live_123",
            None,
        )];
        let ranked = rank_suggestions(
            "getByRole(\"link\", { name: \"Open https://alice:s3cr3t@api.example.com/cb?token=old_tok\" })",
            &matches,
        );
        assert!(!ranked.is_empty());
        assert!(!ranked[0].locator_expr.contains("s3cr3t"));
        assert!(!ranked[0].locator_expr.contains("tok_live_123"));
        assert!(!ranked[0].reason.contains("s3cr3t"));
        assert!(!ranked[0].reason.contains("tok_live_123"));

        let mut ev = TestResultEvent {
            event_type: "test_result".to_string(),
            file: "/repo/tests/a.spec.ts".to_string(),
            line: 10,
            title: "visits https://user:pw@example.com?api_key=secret999".to_string(),
            title_path: vec!["visits https://user:pw@example.com?api_key=secret999".to_string()],
            project_name: "chromium".to_string(),
            engine: "chromium".to_string(),
            status: "failed".to_string(),
            retry: 0,
            duration_ms: 10,
            error_message: Some("Element not found".to_string()),
            error_location: Some("/repo/tests/a.spec.ts:12:5".to_string()),
            locator: Some("getByText(\"https://user:pw@example.com?token=abc123\")".to_string()),
            expected: None,
            actual: None,
            near_matches: Some(matches),
            heal_suggestions: Vec::new(),
            failure_som_path: None,
            diff_paths: None,
            telemetry_events: Vec::new(),
            attachments: Vec::new(),
            repeat_each_index: 0,
            diagnosis: None,
            visited_routes: Vec::new(),
        };
        enrich_test_results(std::slice::from_mut(&mut ev));
        let report = build_heal_report(&[ev]);
        let serialized = serde_json::to_string(&report).expect("serialize heal report");
        assert!(!serialized.contains("s3cr3t"));
        assert!(!serialized.contains("tok_live_123"));
        assert!(!serialized.contains("secret999"));
        assert!(!serialized.contains("abc123"));
        assert!(!serialized.contains("user:pw"));
    }

    #[test]
    fn rejects_outside_workspace_paths_and_symlinks() {
        let base = std::env::temp_dir().join(format!(
            "pr-fix-sec-{}-{}",
            std::process::id(),
            ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let ws = base.join("workspace");
        let outside = base.join("outside.spec.ts");
        let inside = ws.join("inside.spec.ts");
        fs::create_dir_all(&ws).expect("create ws");
        fs::write(&outside, "outside").expect("write outside");
        fs::write(&inside, "inside").expect("write inside");
        let ws_canon = fs::canonicalize(&ws).expect("canon ws");

        assert!(validate_workspace_spec_path(&ws_canon, "inside.spec.ts").is_ok());
        assert!(validate_workspace_spec_path(&ws_canon, "../outside.spec.ts").is_err());
        assert!(validate_workspace_spec_path(&ws_canon, &outside.to_string_lossy()).is_err());

        #[cfg(unix)]
        {
            let link = ws.join("link.spec.ts");
            std::os::unix::fs::symlink(&inside, &link).expect("create symlink");
            let err = validate_workspace_spec_path(&ws_canon, "link.spec.ts")
                .expect_err("symlink must be rejected");
            assert!(err.contains("symlink"), "got {err}");
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn false_positive_matches_stay_below_auto_apply_threshold() {
        let cases = [
            ("getByRole(\"button\", { name: \"add\" })", near(1, "button", "address", None)),
            ("getByRole(\"button\", { name: \"log\" })", near(2, "button", "dialog", None)),
            ("getByRole(\"button\", { name: \"save\" })", near(3, "button", "Do not save", None)),
            ("getByRole(\"button\", { name: \"Edit\" })", near(4, "button", "Delete", None)),
            ("getByRole(\"button\")", near(5, "button", "Submit", None)),
            (
                "getByTestId(\"user-delete\")",
                near(6, "button", "Create", Some("user-create")),
            ),
        ];
        for (orig, cand) in cases {
            let ranked = rank_suggestions(orig, &[cand]);
            if let Some(top) = ranked.first() {
                assert!(
                    top.confidence < DEFAULT_MIN_CONFIDENCE,
                    "false positive {orig} -> {} scored {:.2} >= {DEFAULT_MIN_CONFIDENCE}",
                    top.locator_expr,
                    top.confidence
                );
            }
        }
    }

    #[test]
    fn chained_locators_preserve_scope_prefix() {
        let matches = vec![near(1, "button", "Save changes", None)];
        let ranked = rank_suggestions(
            "locator('.modal').getByRole(\"button\", { name: \"Save\" })",
            &matches,
        );
        assert_eq!(ranked.len(), 1);
        assert_eq!(
            ranked[0].locator_expr,
            "locator('.modal').getByRole('button', { name: 'Save changes' })"
        );

        // Chained modifier tail like `.first()` is not rewritten into an unscoped locator.
        let modifier_ranked = rank_suggestions("locator('.modal').first()", &matches);
        assert!(modifier_ranked.is_empty());
    }

    #[test]
    fn convert_js_quotes_preserves_regex_literals_with_quotes() {
        let expr = "getByRole('button', { name: /it's ok/i })";
        assert_eq!(
            convert_js_quotes(expr, '"'),
            "getByRole(\"button\", { name: /it's ok/i })"
        );
        assert_eq!(extract_js_string_literals("'button', { name: /it's ok/i }"), vec!["button"]);
    }

    #[test]
    fn clean_selector_supports_single_and_double_quoted_attributes() {
        assert_eq!(
            clean_selector_for_similarity("[data-testid='checkout-btn']"),
            "checkout-btn"
        );
        assert_eq!(
            clean_selector_for_similarity("[data-testid=\"checkout-btn\"]"),
            "checkout-btn"
        );
    }
}
