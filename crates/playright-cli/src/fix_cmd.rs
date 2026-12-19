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
pub(crate) const HEAL_VERIFIED_FILENAME: &str = ".playright-heal-verified.json";
pub(crate) const HEAL_SCHEMA_VERSION: u32 = 1;
pub(crate) const DEFAULT_MIN_CONFIDENCE: f64 = 0.75;
pub(crate) const DEFAULT_VERIFY_TIMEOUT_MS: u64 = 30_000;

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) verified: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct HealEntry {
    pub(crate) file: String,
    pub(crate) line: u32,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "testLine")]
    pub(crate) test_line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "testTitle")]
    pub(crate) test_title: Option<String>,
    #[serde(alias = "originalLocator")]
    pub(crate) original_locator: String,
    pub(crate) suggestions: Vec<HealSuggestion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "verifiedLocator")]
    pub(crate) verified_locator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "verifiedBeforeLine")]
    pub(crate) verified_before_line: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "verifiedAfterLine")]
    pub(crate) verified_after_line: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "verificationAttempts")]
    pub(crate) verification_attempts: Option<usize>,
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
    pub(crate) filter_spec: Option<PathBuf>,
    pub(crate) apply: bool,
    pub(crate) dry_run: bool,
    pub(crate) verify: bool,
    pub(crate) timeout_ms: Option<u64>,
    pub(crate) min_confidence: f64,
    pub(crate) json: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct VerifyAttemptOutput {
    pub(crate) locator_expr: String,
    pub(crate) confidence: f64,
    pub(crate) passed: bool,
    pub(crate) duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct FixItemOutput {
    pub(crate) file: String,
    pub(crate) line: u32,
    pub(crate) status: String,
    pub(crate) original_locator: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) suggested_locator: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) confidence: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) before_line: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) after_line: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) skip_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) attempts: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) candidate_attempts: Vec<VerifyAttemptOutput>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct FixSummaryOutput {
    pub(crate) report_path: String,
    pub(crate) applied: bool,
    #[serde(default)]
    pub(crate) dry_run: bool,
    #[serde(default)]
    pub(crate) verify: bool,
    pub(crate) min_confidence: f64,
    pub(crate) total_entries: usize,
    pub(crate) matched: usize,
    pub(crate) applied_count: usize,
    #[serde(default)]
    pub(crate) verified_count: usize,
    #[serde(default)]
    pub(crate) verification_failed_count: usize,
    pub(crate) skipped_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) verified_report_path: Option<String>,
    pub(crate) fixes: Vec<FixItemOutput>,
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
                    test_line: (r.line > 0).then_some(r.line),
                    test_title: title,
                    original_locator: crate::format::redact_url_secrets(original_locator),
                    suggestions: redacted_suggestions,
                    verified: None,
                    verified_locator: None,
                    verified_before_line: None,
                    verified_after_line: None,
                    verification_attempts: None,
                },
            );
        }
    }

    HealReport {
        schema_version: HEAL_SCHEMA_VERSION,
        entries: dedup.into_values().collect(),
    }
}

/// Persists `test-results/.playright-heal.json` atomically (`0600`) after a test run.
pub(crate) fn save_heal_report(results_dir: &Path, results: &[TestResultEvent]) {
    let report = build_heal_report(results);
    let path = results_dir.join(HEAL_FILENAME);
    if let Ok(json) = serde_json::to_string_pretty(&report) {
        let _ = write_atomic_0600(&path, json.as_bytes());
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
        verified: s.verified,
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
                verified: None,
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
                    verified: None,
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
                verified: None,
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
                verified: None,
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
                verified: None,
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
                    verified: None,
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
                verified: None,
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
                        verified: None,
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
                verified: None,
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

/// Rewrites `original_locator` with `candidate_expr` on a single source line, preserving quote style
/// and ensuring the replacement never introduces raw newlines (preventing line-offset shifts).
pub(crate) fn rewrite_locator_on_line(
    before_line: &str,
    original_locator: &str,
    candidate_expr: &str,
) -> Result<(String, String), String> {
    if candidate_expr.contains("[REDACTED]") {
        return Err(
            "refusing to apply suggestion containing redacted secret placeholder".to_string(),
        );
    }
    let collapsed_candidate = collapse_unquoted_newlines(candidate_expr);
    if let (Some(orig_prefix), _) = split_chained_locator(original_locator.trim()) {
        let sugg_prefix = split_chained_locator(collapsed_candidate.trim()).0;
        if sugg_prefix.map(normalize_locator_for_cmp)
            != Some(normalize_locator_for_cmp(orig_prefix))
        {
            return Err("refusing to replace chained locator with unscoped suggestion".to_string());
        }
    }

    match find_locator_span_on_line(before_line, original_locator) {
        LineMatch::Unique {
            start,
            end,
            uses_double_quotes,
        } => {
            let replacement = if uses_double_quotes {
                convert_js_quotes(&collapsed_candidate, '"')
            } else {
                convert_js_quotes(&collapsed_candidate, '\'')
            };
            if replacement.contains('\n') || replacement.contains('\r') {
                return Err(
                    "refusing multi-line locator replacement that would shift spec line numbers"
                        .to_string(),
                );
            }
            let mut after_line =
                String::with_capacity(before_line.len() - (end - start) + replacement.len());
            after_line.push_str(&before_line[..start]);
            after_line.push_str(&replacement);
            after_line.push_str(&before_line[end..]);
            if after_line.contains('\n') || after_line.contains('\r') {
                return Err(
                    "refusing multi-line locator replacement that would shift spec line numbers"
                        .to_string(),
                );
            }
            Ok((replacement, after_line))
        }
        LineMatch::Ambiguous => Err(
            "original locator appears multiple times on line; refusing ambiguous edit".to_string(),
        ),
        LineMatch::NotFound => {
            Err("original locator not found on line (file may have been edited)".to_string())
        }
    }
}

fn collapse_unquoted_newlines(expr: &str) -> String {
    if !expr.contains(['\n', '\r']) {
        return expr.to_string();
    }
    let mut out = String::with_capacity(expr.len());
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in expr.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if ch == '\\' {
                out.push(ch);
                escaped = true;
            } else if ch == q {
                out.push(ch);
                quote = None;
            } else if ch == '\n' {
                out.push_str("\\n");
            } else if ch == '\r' {
                out.push_str("\\r");
            } else {
                out.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                out.push(ch);
            }
            '\n' | '\r' => {
                if !out.ends_with(' ') {
                    out.push(' ');
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn write_atomic(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!("refusing to overwrite symlink `{}`", path.display());
    }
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

/// Atomically writes an artifact file with owner-only `0600` permissions (`ADR-006`),
/// rejecting symlinks on both the parent directory and target path.
pub(crate) fn write_atomic_0600(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if fs::symlink_metadata(parent).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!(
            "refusing to write artifact through symlink directory `{}`",
            parent.display()
        );
    }
    fs::create_dir_all(parent)?;
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!("refusing to write artifact to symlink `{}`", path.display());
    }
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("artifact.json");
    let tmp_path = parent.join(format!(
        ".{file_name}.playright-{}-{seq}.tmp",
        std::process::id()
    ));
    let write_res = (|| -> anyhow::Result<()> {
        let mut open_opts = fs::OpenOptions::new();
        open_opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open_opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut f = open_opts.open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(contents)?;
        f.sync_all()?;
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

#[derive(Debug)]
struct SpecSnapshotState {
    committed_bytes: Vec<u8>,
    dirty_on_disk: bool,
}

/// RAII rollback guard guaranteeing that any spec file temporarily patched during
/// `playright fix --verify` is atomically restored to its last committed bytes
/// (or original bytes under `--dry-run` / failure / panic / early error).
struct SpecRollbackGuard {
    files: BTreeMap<PathBuf, SpecSnapshotState>,
}

impl SpecRollbackGuard {
    fn new() -> Self {
        Self {
            files: BTreeMap::new(),
        }
    }

    fn ensure_snapshotted(&mut self, path: &Path, original_bytes: &[u8]) {
        self.files
            .entry(path.to_path_buf())
            .or_insert_with(|| SpecSnapshotState {
                committed_bytes: original_bytes.to_vec(),
                dirty_on_disk: false,
            });
    }

    fn stage_candidate(&mut self, path: &Path, candidate_bytes: &[u8]) -> anyhow::Result<()> {
        if let Some(st) = self.files.get_mut(path) {
            st.dirty_on_disk = true;
        }
        write_atomic(path, candidate_bytes)
            .with_context(|| format!("failed to stage candidate patch for {}", path.display()))
    }

    fn commit(&mut self, path: &Path, verified_bytes: Vec<u8>) {
        if let Some(st) = self.files.get_mut(path) {
            st.committed_bytes = verified_bytes;
            st.dirty_on_disk = false;
        }
    }

    fn restore_committed(&mut self, path: &Path) -> anyhow::Result<()> {
        if let Some(st) = self.files.get_mut(path) {
            write_atomic(path, &st.committed_bytes)
                .with_context(|| format!("failed to restore spec {}", path.display()))?;
            st.dirty_on_disk = false;
        }
        Ok(())
    }
}

impl Drop for SpecRollbackGuard {
    fn drop(&mut self) {
        for (path, st) in &mut self.files {
            if st.dirty_on_disk {
                let _ = write_atomic(path, &st.committed_bytes);
                st.dirty_on_disk = false;
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct VerifyTargetRequest<'a> {
    pub(crate) cwd: &'a Path,
    pub(crate) spec_path: &'a Path,
    pub(crate) statement_line: u32,
    pub(crate) test_line: Option<u32>,
    pub(crate) test_title: Option<&'a str>,
    pub(crate) timeout_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub(crate) struct VerifyOutcome {
    pub(crate) passed: bool,
    pub(crate) duration_ms: u64,
    pub(crate) error: Option<String>,
}

pub(crate) trait CandidateVerifier {
    fn verify(&mut self, req: &VerifyTargetRequest<'_>) -> VerifyOutcome;
}

struct TempVerifyOutputDir(PathBuf);

impl TempVerifyOutputDir {
    fn create() -> anyhow::Result<Self> {
        let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "playright-fix-verify-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
        Ok(Self(dir))
    }
}

impl Drop for TempVerifyOutputDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn escape_regex_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        if matches!(
            ch,
            '\\' | '^' | '$' | '.' | '|' | '?' | '*' | '+' | '(' | ')' | '[' | ']' | '{' | '}'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Builds a `--grep` pattern matching `@crewkit/playright`'s `titlePath.join(' ')`
/// when `HealEntry.test_title` was formatted with `" > "` separators.
pub(crate) fn build_test_title_grep_regex(test_title: &str) -> Option<String> {
    let trimmed = test_title.trim();
    if trimmed.is_empty() || trimmed.contains("[REDACTED]") {
        return None;
    }
    let parts: Vec<String> = trimmed
        .split(" > ")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(escape_regex_literal)
        .collect();
    if parts.is_empty() {
        return None;
    }
    Some(format!("^{}$", parts.join(r"(?:\s+>\s+|\s+)")))
}

/// Finds the 1-based line number of the nearest enclosing `test(` / `it(` declaration
/// at or above `statement_line` (1-based) so `spec.ts:<line>` matches `worker.ts`'s
/// `Math.abs(t.line - lineFilter) <= 3` filter even when `test_title` is absent.
fn infer_enclosing_test_line(lines: &[String], statement_line: u32) -> Option<u32> {
    if statement_line == 0 || lines.is_empty() {
        return None;
    }
    let max_idx = ((statement_line - 1) as usize).min(lines.len() - 1);
    for idx in (0..=max_idx).rev() {
        let trimmed = lines[idx].trim_start();
        let is_test_decl = trimmed.starts_with("test(")
            || trimmed.starts_with("test.only(")
            || trimmed.starts_with("test.fixme(")
            || trimmed.starts_with("it(")
            || trimmed.starts_with("it.only(");
        if is_test_decl {
            return Some((idx + 1) as u32);
        }
    }
    None
}

pub(crate) struct LivePlayrightVerifier {
    pub(crate) runtime_dir: Option<PathBuf>,
}

impl CandidateVerifier for LivePlayrightVerifier {
    fn verify(&mut self, req: &VerifyTargetRequest<'_>) -> VerifyOutcome {
        let started = std::time::Instant::now();
        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(err) => {
                return VerifyOutcome {
                    passed: false,
                    duration_ms: 0,
                    error: Some(format!("failed to resolve playright executable: {err}")),
                };
            }
        };
        let tmp_out = match TempVerifyOutputDir::create() {
            Ok(d) => d,
            Err(err) => {
                return VerifyOutcome {
                    passed: false,
                    duration_ms: 0,
                    error: Some(format!("failed to create temp verification dir: {err}")),
                };
            }
        };

        let per_test_timeout_ms = req
            .timeout_ms
            .filter(|&ms| ms > 0)
            .unwrap_or(DEFAULT_VERIFY_TIMEOUT_MS);
        let wall_timeout = std::time::Duration::from_millis(
            per_test_timeout_ms.saturating_add(15_000).clamp(2_000, 300_000),
        );

        let mut cmd = std::process::Command::new(&exe);
        if let Some(ref rt) = self.runtime_dir {
            cmd.env("PLAYRIGHT_RUNTIME_DIR", rt);
        }
        cmd.current_dir(req.cwd)
            .arg("test")
            .arg("--json")
            .arg("--retries=0")
            .arg("--workers=1")
            .arg("--timeout")
            .arg(per_test_timeout_ms.to_string())
            .arg("--output")
            .arg(&tmp_out.0)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        let grep_opt = req.test_title.and_then(build_test_title_grep_regex);
        if let Some(ref pattern) = grep_opt {
            cmd.arg(format!("--grep={pattern}"));
        }

        let target_arg = match req.test_line.filter(|&l| l > 0) {
            Some(tl) => format!("{}:{tl}", req.spec_path.display()),
            None if grep_opt.is_some() => req.spec_path.display().to_string(),
            None if req.statement_line > 0 => {
                format!("{}:{}", req.spec_path.display(), req.statement_line)
            }
            None => req.spec_path.display().to_string(),
        };
        cmd.arg("--").arg(target_arg);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                return VerifyOutcome {
                    passed: false,
                    duration_ms: started.elapsed().as_millis() as u64,
                    error: Some(format!("failed to spawn `playright test`: {err}")),
                };
            }
        };

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let stdout_handle = std::thread::spawn(move || -> Vec<u8> {
            let mut buf = Vec::new();
            if let Some(mut p) = stdout_pipe {
                use std::io::Read;
                let _ = p.read_to_end(&mut buf);
            }
            buf
        });
        let stderr_handle = std::thread::spawn(move || -> Vec<u8> {
            let mut buf = Vec::new();
            if let Some(mut p) = stderr_pipe {
                use std::io::Read;
                let _ = p.read_to_end(&mut buf);
            }
            buf
        });

        let deadline = std::time::Instant::now() + wall_timeout;
        let mut timed_out = false;
        let exit_status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if std::time::Instant::now() >= deadline {
                        timed_out = true;
                        // Terminate exact child handle only (never pkill/killall) and reap it.
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };

        let stdout_bytes = stdout_handle.join().unwrap_or_default();
        let stderr_bytes = stderr_handle.join().unwrap_or_default();
        let duration_ms = started.elapsed().as_millis() as u64;

        if timed_out {
            return VerifyOutcome {
                passed: false,
                duration_ms,
                error: Some(format!(
                    "verification timed out after {}ms",
                    wall_timeout.as_millis()
                )),
            };
        }

        let stdout_str = String::from_utf8_lossy(&stdout_bytes);
        let stderr_str = String::from_utf8_lossy(&stderr_bytes);
        let results_file = tmp_out.0.join("results.json");
        let parsed_json = parse_verify_json_report(&stdout_str).or_else(|| {
            fs::read_to_string(&results_file)
                .ok()
                .and_then(|s| parse_verify_json_report(&s))
        });

        let status_ok = exit_status.is_some_and(|s| s.success());
        if let Some((passed_cnt, failed_cnt, interrupted_cnt, first_err)) = parsed_json {
            if status_ok && passed_cnt >= 1 && failed_cnt == 0 && interrupted_cnt == 0 {
                return VerifyOutcome {
                    passed: true,
                    duration_ms,
                    error: None,
                };
            }
            let reason = first_err.unwrap_or_else(|| {
                if passed_cnt == 0 && failed_cnt == 0 {
                    "target test did not match or zero tests executed".to_string()
                } else {
                    format!(
                        "test run failed (passed={passed_cnt}, failed={failed_cnt}, interrupted={interrupted_cnt})"
                    )
                }
            });
            return VerifyOutcome {
                passed: false,
                duration_ms,
                error: Some(crate::trace_viewer::redact_ai_prompt_secrets(&reason)),
            };
        }

        let fallback_err = if !stderr_str.trim().is_empty() {
            stderr_str.trim().lines().next().unwrap_or("verification failed").to_string()
        } else if !stdout_str.trim().is_empty() {
            stdout_str.trim().lines().next().unwrap_or("verification failed").to_string()
        } else {
            format!(
                "verification exited with status {:?}",
                exit_status.and_then(|s| s.code())
            )
        };
        VerifyOutcome {
            passed: false,
            duration_ms,
            error: Some(crate::trace_viewer::redact_ai_prompt_secrets(&fallback_err)),
        }
    }
}

fn parse_verify_json_report(raw: &str) -> Option<(u64, u64, u64, Option<String>)> {
    let val: serde_json::Value = serde_json::from_str(raw).ok().or_else(|| {
        let start = raw.find('{')?;
        let end = raw.rfind('}')?;
        if end < start {
            return None;
        }
        serde_json::from_str(&raw[start..=end]).ok()
    })?;
    let stats = val.get("stats")?;
    let passed = stats.get("passed").and_then(serde_json::Value::as_u64).unwrap_or(0);
    let failed = stats.get("failed").and_then(serde_json::Value::as_u64).unwrap_or(0);
    let interrupted = stats
        .get("interrupted")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let first_err = val
        .get("tests")
        .and_then(serde_json::Value::as_array)
        .and_then(|arr| {
            arr.iter().find_map(|t| {
                let st = t.get("status").and_then(serde_json::Value::as_str).unwrap_or("");
                if st != "passed" && st != "skipped" {
                    t.get("errorMessage")
                        .and_then(serde_json::Value::as_str)
                        .and_then(|m| m.lines().next())
                        .map(str::to_string)
                } else {
                    None
                }
            })
        });
    Some((passed, failed, interrupted, first_err))
}

/// Runs `playright fix [path] [--apply] [--dry-run] [--verify] [--timeout-ms <ms>] [--min-confidence <0.0..1.0>] [--json]`.
pub(crate) fn run_fix_command(opts: FixCmdOpts) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let mut verifier = LivePlayrightVerifier { runtime_dir: None };
    let (summary, files_modified) = execute_fix_in_dir(&cwd, &opts, &mut verifier)?;
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        print_human_fix_summary(&summary, &cwd, files_modified);
    }
    Ok(())
}

pub(crate) fn execute_fix_in_dir(
    cwd: &Path,
    opts: &FixCmdOpts,
    verifier: &mut dyn CandidateVerifier,
) -> anyhow::Result<(FixSummaryOutput, usize)> {
    if !opts.min_confidence.is_finite() || !(0.0..=1.0).contains(&opts.min_confidence) {
        bail!(
            "--min-confidence must be between 0.0 and 1.0 (got {})",
            opts.min_confidence
        );
    }
    if let Some(ms) = opts.timeout_ms {
        if ms == 0 {
            bail!("--timeout-ms must be greater than 0");
        }
    }

    // `--verify` keeps verified patches unless `--dry-run` was explicitly passed.
    let should_apply = (opts.apply || opts.verify) && !opts.dry_run;
    let cwd_canon = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let (report_path, resolved_filter) = resolve_report_and_filter(cwd, opts.path.as_deref())?;
    let filter_path = opts.filter_spec.clone().or(resolved_filter);
    let mut report = load_heal_report(&report_path)?;

    let selected_indices: Vec<usize> = report
        .entries
        .iter()
        .enumerate()
        .filter_map(|(idx, e)| {
            let Some(ref filt) = filter_path else {
                return Some(idx);
            };
            let entry_path = resolve_entry_file(cwd, &e.file);
            matches_filter(&entry_path, filt).then_some(idx)
        })
        .collect();

    let mut file_cache: BTreeMap<PathBuf, (Vec<String>, &'static str, bool)> = BTreeMap::new();
    let mut dirty_files: HashSet<PathBuf> = HashSet::new();
    let mut rollback_guard = SpecRollbackGuard::new();
    let mut fixes: Vec<FixItemOutput> = Vec::new();
    let mut matched = 0usize;
    let mut applied_count = 0usize;
    let mut verified_count = 0usize;
    let mut verification_failed_count = 0usize;
    let mut skipped_count = 0usize;

    for &entry_idx in &selected_indices {
        let entry = report.entries[entry_idx].clone();

        // Collect all candidates meeting `--min-confidence` ranked highest confidence first.
        let mut ranked_indices: Vec<usize> = entry
            .suggestions
            .iter()
            .enumerate()
            .filter_map(|(i, s)| (s.confidence >= opts.min_confidence).then_some(i))
            .collect();
        ranked_indices.sort_by(|&a, &b| {
            entry.suggestions[b]
                .confidence
                .total_cmp(&entry.suggestions[a].confidence)
        });

        let Some(&top_idx) = ranked_indices.first() else {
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
                verified: None,
                attempts: None,
                candidate_attempts: Vec::new(),
            });
            continue;
        };

        let top_suggestion = &entry.suggestions[top_idx];

        let resolved_file = match validate_workspace_spec_path(&cwd_canon, &entry.file) {
            Ok(p) => p,
            Err(skip_reason) => {
                skipped_count += 1;
                fixes.push(FixItemOutput {
                    file: entry.file.clone(),
                    line: entry.line,
                    status: "skipped".to_string(),
                    original_locator: entry.original_locator.clone(),
                    suggested_locator: Some(top_suggestion.locator_expr.clone()),
                    confidence: Some(top_suggestion.confidence),
                    reason: Some(top_suggestion.reason.clone()),
                    before_line: None,
                    after_line: None,
                    skip_reason: Some(skip_reason),
                    verified: None,
                    attempts: None,
                    candidate_attempts: Vec::new(),
                });
                continue;
            }
        };

        if !file_cache.contains_key(&resolved_file) {
            match fs::read(&resolved_file) {
                Ok(raw_bytes) => {
                    if opts.verify {
                        rollback_guard.ensure_snapshotted(&resolved_file, &raw_bytes);
                    }
                    match String::from_utf8(raw_bytes) {
                        Ok(content) => {
                            file_cache.insert(
                                resolved_file.clone(),
                                split_lines_preserving_style(&content),
                            );
                        }
                        Err(err) => {
                            skipped_count += 1;
                            fixes.push(FixItemOutput {
                                file: entry.file.clone(),
                                line: entry.line,
                                status: "skipped".to_string(),
                                original_locator: entry.original_locator.clone(),
                                suggested_locator: Some(top_suggestion.locator_expr.clone()),
                                confidence: Some(top_suggestion.confidence),
                                reason: Some(top_suggestion.reason.clone()),
                                before_line: None,
                                after_line: None,
                                skip_reason: Some(format!("spec file is not valid UTF-8: {err}")),
                                verified: None,
                                attempts: None,
                                candidate_attempts: Vec::new(),
                            });
                            continue;
                        }
                    }
                }
                Err(err) => {
                    skipped_count += 1;
                    fixes.push(FixItemOutput {
                        file: entry.file.clone(),
                        line: entry.line,
                        status: "skipped".to_string(),
                        original_locator: entry.original_locator.clone(),
                        suggested_locator: Some(top_suggestion.locator_expr.clone()),
                        confidence: Some(top_suggestion.confidence),
                        reason: Some(top_suggestion.reason.clone()),
                        before_line: None,
                        after_line: None,
                        skip_reason: Some(format!("could not read spec file: {err}")),
                        verified: None,
                        attempts: None,
                        candidate_attempts: Vec::new(),
                    });
                    continue;
                }
            }
        }

        let (lines, eol, trailing_newline) = file_cache
            .get_mut(&resolved_file)
            .expect("inserted into file_cache above");
        let eol_copy = *eol;
        let trailing_copy = *trailing_newline;

        if entry.line == 0 || (entry.line as usize) > lines.len() {
            skipped_count += 1;
            fixes.push(FixItemOutput {
                file: entry.file.clone(),
                line: entry.line,
                status: "skipped".to_string(),
                original_locator: entry.original_locator.clone(),
                suggested_locator: Some(top_suggestion.locator_expr.clone()),
                confidence: Some(top_suggestion.confidence),
                reason: Some(top_suggestion.reason.clone()),
                before_line: None,
                after_line: None,
                skip_reason: Some(format!(
                    "line {} is out of range (file has {} lines)",
                    entry.line,
                    lines.len()
                )),
                verified: None,
                attempts: None,
                candidate_attempts: Vec::new(),
            });
            continue;
        }

        let line_idx = (entry.line - 1) as usize;
        let before_line = lines[line_idx].clone();

        if !opts.verify {
            match rewrite_locator_on_line(
                &before_line,
                &entry.original_locator,
                &top_suggestion.locator_expr,
            ) {
                Ok((replacement, after_line)) => {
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
                        confidence: Some(top_suggestion.confidence),
                        reason: Some(top_suggestion.reason.clone()),
                        before_line: Some(before_line),
                        after_line: Some(after_line),
                        skip_reason: None,
                        verified: None,
                        attempts: None,
                        candidate_attempts: Vec::new(),
                    });
                }
                Err(reason) => {
                    let has_before = reason.contains("appears multiple times")
                        || reason.contains("not found on line");
                    let formatted_reason = if reason.contains("appears multiple times") {
                        format!(
                            "original locator appears multiple times on line {}; refusing ambiguous edit",
                            entry.line
                        )
                    } else if reason.contains("not found on line") {
                        format!(
                            "original locator not found on line {} (file may have been edited)",
                            entry.line
                        )
                    } else {
                        reason
                    };
                    skipped_count += 1;
                    fixes.push(FixItemOutput {
                        file: entry.file.clone(),
                        line: entry.line,
                        status: "skipped".to_string(),
                        original_locator: entry.original_locator.clone(),
                        suggested_locator: Some(top_suggestion.locator_expr.clone()),
                        confidence: Some(top_suggestion.confidence),
                        reason: Some(top_suggestion.reason.clone()),
                        before_line: has_before.then_some(before_line),
                        after_line: None,
                        skip_reason: Some(formatted_reason),
                        verified: None,
                        attempts: None,
                        candidate_attempts: Vec::new(),
                    });
                }
            }
            continue;
        }

        // Closed-loop `--verify` mode: evaluate ranked candidates against live playrightd.
        let mut eligible_candidates: Vec<(usize, String, String)> = Vec::new();
        let mut first_rewrite_err: Option<String> = None;
        for &cand_idx in &ranked_indices {
            let cand = &entry.suggestions[cand_idx];
            match rewrite_locator_on_line(&before_line, &entry.original_locator, &cand.locator_expr)
            {
                Ok((replacement, after_line)) => {
                    eligible_candidates.push((cand_idx, replacement, after_line));
                }
                Err(err) => {
                    if first_rewrite_err.is_none() {
                        first_rewrite_err = Some(err);
                    }
                }
            }
        }

        if eligible_candidates.is_empty() {
            let reason = first_rewrite_err.unwrap_or_else(|| "no valid candidate".to_string());
            let has_before =
                reason.contains("appears multiple times") || reason.contains("not found on line");
            let formatted_reason = if reason.contains("appears multiple times") {
                format!(
                    "original locator appears multiple times on line {}; refusing ambiguous edit",
                    entry.line
                )
            } else if reason.contains("not found on line") {
                format!(
                    "original locator not found on line {} (file may have been edited)",
                    entry.line
                )
            } else {
                reason
            };
            skipped_count += 1;
            fixes.push(FixItemOutput {
                file: entry.file.clone(),
                line: entry.line,
                status: "skipped".to_string(),
                original_locator: entry.original_locator.clone(),
                suggested_locator: Some(top_suggestion.locator_expr.clone()),
                confidence: Some(top_suggestion.confidence),
                reason: Some(top_suggestion.reason.clone()),
                before_line: has_before.then_some(before_line),
                after_line: None,
                skip_reason: Some(formatted_reason),
                verified: None,
                attempts: None,
                candidate_attempts: Vec::new(),
            });
            continue;
        }

        matched += 1;
        let effective_test_line = entry
            .test_line
            .or_else(|| infer_enclosing_test_line(lines, entry.line));

        let mut attempt_records: Vec<VerifyAttemptOutput> = Vec::new();
        let mut winning: Option<(usize, String, String)> = None;

        for (cand_idx, replacement, after_line) in eligible_candidates {
            let cand_conf = entry.suggestions[cand_idx].confidence;
            let mut trial_lines = lines.clone();
            trial_lines[line_idx] = after_line.clone();
            let trial_content = join_lines_preserving_style(&trial_lines, eol_copy, trailing_copy);

            rollback_guard.stage_candidate(&resolved_file, trial_content.as_bytes())?;

            let outcome = verifier.verify(&VerifyTargetRequest {
                cwd: &cwd_canon,
                spec_path: &resolved_file,
                statement_line: entry.line,
                test_line: effective_test_line,
                test_title: entry.test_title.as_deref(),
                timeout_ms: opts.timeout_ms,
            });

            attempt_records.push(VerifyAttemptOutput {
                locator_expr: crate::trace_viewer::redact_ai_prompt_secrets(&replacement),
                confidence: cand_conf,
                passed: outcome.passed,
                duration_ms: outcome.duration_ms,
                error: outcome
                    .error
                    .map(|e| crate::trace_viewer::redact_ai_prompt_secrets(&e)),
            });

            if outcome.passed {
                report.entries[entry_idx].suggestions[cand_idx].verified = Some(true);
                winning = Some((cand_idx, replacement, after_line));
                break;
            } else {
                report.entries[entry_idx].suggestions[cand_idx].verified = Some(false);
            }
        }

        let attempts_len = attempt_records.len();
        if let Some((win_idx, replacement, after_line)) = winning {
            let win_sugg = &entry.suggestions[win_idx];
            verified_count += 1;
            report.entries[entry_idx].verified = Some(true);
            report.entries[entry_idx].verified_locator =
                Some(crate::trace_viewer::redact_ai_prompt_secrets(&replacement));
            report.entries[entry_idx].verified_before_line =
                Some(crate::trace_viewer::redact_ai_prompt_secrets(&before_line));
            report.entries[entry_idx].verified_after_line =
                Some(crate::trace_viewer::redact_ai_prompt_secrets(&after_line));
            report.entries[entry_idx].verification_attempts = Some(attempts_len);

            let status = if opts.dry_run {
                rollback_guard.restore_committed(&resolved_file)?;
                "verified (dry-run)"
            } else {
                lines[line_idx] = after_line.clone();
                let committed_content =
                    join_lines_preserving_style(lines, eol_copy, trailing_copy);
                rollback_guard.commit(&resolved_file, committed_content.into_bytes());
                dirty_files.insert(resolved_file.clone());
                applied_count += 1;
                "verified"
            };

            fixes.push(FixItemOutput {
                file: entry.file.clone(),
                line: entry.line,
                status: status.to_string(),
                original_locator: entry.original_locator.clone(),
                suggested_locator: Some(replacement),
                confidence: Some(win_sugg.confidence),
                reason: Some(win_sugg.reason.clone()),
                before_line: Some(before_line),
                after_line: Some(after_line),
                skip_reason: None,
                verified: Some(true),
                attempts: Some(attempts_len),
                candidate_attempts: attempt_records,
            });
        } else {
            // Atomically restore the original / pre-entry committed bytes so broken heals never persist.
            rollback_guard.restore_committed(&resolved_file)?;
            verification_failed_count += 1;
            report.entries[entry_idx].verified = Some(false);
            report.entries[entry_idx].verification_attempts = Some(attempts_len);

            let last_err = attempt_records
                .last()
                .and_then(|a| a.error.clone())
                .unwrap_or_else(|| "all candidate locators failed live verification".to_string());
            fixes.push(FixItemOutput {
                file: entry.file.clone(),
                line: entry.line,
                status: "verification_failed".to_string(),
                original_locator: entry.original_locator.clone(),
                suggested_locator: Some(top_suggestion.locator_expr.clone()),
                confidence: Some(top_suggestion.confidence),
                reason: Some(top_suggestion.reason.clone()),
                before_line: Some(before_line),
                after_line: None,
                skip_reason: Some(format!(
                    "failed live verification after {attempts_len} candidate(s): {last_err}"
                )),
                verified: Some(false),
                attempts: Some(attempts_len),
                candidate_attempts: attempt_records,
            });
        }
    }

    if !opts.verify && should_apply {
        for path in &dirty_files {
            if let Some((lines, eol, trailing_newline)) = file_cache.get(path) {
                let updated = join_lines_preserving_style(lines, eol, *trailing_newline);
                write_atomic(path, updated.as_bytes())
                    .with_context(|| format!("failed to write patched spec {}", path.display()))?;
            }
        }
    }

    let mut verified_report_path: Option<String> = None;
    if opts.verify {
        if let Some(v_path) = persist_verified_heal_metadata(&cwd_canon, &report_path, &report) {
            verified_report_path = Some(v_path.to_string_lossy().to_string());
        }
    }

    let summary = FixSummaryOutput {
        report_path: report_path.to_string_lossy().to_string(),
        applied: (!opts.verify || applied_count > 0) && should_apply,
        dry_run: opts.dry_run,
        verify: opts.verify,
        min_confidence: opts.min_confidence,
        total_entries: selected_indices.len(),
        matched,
        applied_count,
        verified_count,
        verification_failed_count,
        skipped_count,
        verified_report_path,
        fixes,
    };

    Ok((summary, dirty_files.len()))
}

fn persist_verified_heal_metadata(
    cwd_canon: &Path,
    report_path: &Path,
    report: &HealReport,
) -> Option<PathBuf> {
    let serialized = serde_json::to_string_pretty(report).ok()?;
    let raw_report_dir = report_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(cwd_canon);

    let target_dir = fs::canonicalize(raw_report_dir)
        .ok()
        .filter(|canon| canon.starts_with(cwd_canon) && !path_contains_auth_dir(canon))
        .unwrap_or_else(|| cwd_canon.join("test-results"));

    // Update `.playright-heal.json` (without clobbering `results.json` if report_path was a test report).
    let heal_json_path = if report_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with("heal.json"))
        && fs::canonicalize(raw_report_dir)
            .ok()
            .is_some_and(|c| c.starts_with(cwd_canon) && !path_contains_auth_dir(&c))
    {
        report_path.to_path_buf()
    } else {
        target_dir.join(HEAL_FILENAME)
    };
    let _ = write_atomic_0600(&heal_json_path, serialized.as_bytes());

    let verified_path = target_dir.join(HEAL_VERIFIED_FILENAME);
    write_atomic_0600(&verified_path, serialized.as_bytes()).ok()?;
    Some(verified_path)
}

fn resolve_entry_file(cwd: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

pub(crate) fn path_contains_auth_dir(path: &Path) -> bool {
    path.components()
        .any(|c| c.as_os_str().to_str().is_some_and(|s| s.eq_ignore_ascii_case(".auth")))
}

/// Validates that `raw` points to a regular (non-symlink) file strictly inside `cwd_canon`,
/// preventing path traversal, `.auth` access, or symlink overwrite from crafted heal reports.
pub(crate) fn validate_workspace_spec_path(cwd_canon: &Path, raw: &str) -> Result<PathBuf, String> {
    if raw.contains('\0') {
        return Err("invalid NUL byte in spec path".to_string());
    }
    let candidate = resolve_entry_file(cwd_canon, raw);
    if path_contains_auth_dir(&candidate) {
        return Err("refusing to access protected .auth directory".to_string());
    }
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
    if path_contains_auth_dir(&canon) {
        return Err("refusing to access protected .auth directory".to_string());
    }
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
        if item.status == "verification_failed" {
            println!(
                "FAIL  {rel}:{} — {} (rolled back to original)",
                item.line,
                item.skip_reason.as_deref().unwrap_or("verification_failed")
            );
            continue;
        }
        let pct = item.confidence.unwrap_or(0.0) * 100.0;
        let reason = item.reason.as_deref().unwrap_or("");
        let badge = match item.status.as_str() {
            "verified" => " [VERIFIED PASS]",
            "verified (dry-run)" => " [VERIFIED PASS — dry-run]",
            _ => "",
        };
        println!("--- {rel}");
        println!("+++ {rel}");
        println!(
            "@@ -{},1 +{},1 @@{badge}  (confidence: {pct:.0}% — {reason})",
            item.line, item.line
        );
        if let Some(ref before) = item.before_line {
            println!("-{before}");
        }
        if let Some(ref after) = item.after_line {
            println!("+{after}");
        }
        println!();
    }

    if summary.verify {
        if summary.dry_run {
            println!(
                "Verified {} fix(es) (dry-run — original files restored; {} verification_failed, {} skipped).",
                summary.verified_count,
                summary.verification_failed_count,
                summary.skipped_count
            );
        } else if summary.applied {
            println!(
                "Verified and applied {} fix(es) across {} file(s) ({} verification_failed, {} skipped).",
                summary.applied_count,
                files_modified,
                summary.verification_failed_count,
                summary.skipped_count
            );
        } else {
            println!(
                "No fixes verified ({} verification_failed, {} skipped; original files untouched).",
                summary.verification_failed_count,
                summary.skipped_count
            );
        }
    } else if summary.applied {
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
            "{} fix(es) ready (dry-run){}. Run `playright fix --apply` or `playright fix --verify` to apply.",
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

    struct ClosureVerifier<F>(F);

    impl<F> CandidateVerifier for ClosureVerifier<F>
    where
        F: FnMut(&VerifyTargetRequest<'_>) -> VerifyOutcome,
    {
        fn verify(&mut self, req: &VerifyTargetRequest<'_>) -> VerifyOutcome {
            (self.0)(req)
        }
    }

    fn make_verify_ws(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pr-fix-verify-{label}-{}-{}",
            std::process::id(),
            ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("tests")).unwrap();
        fs::create_dir_all(dir.join("test-results")).unwrap();
        fs::canonicalize(&dir).unwrap_or(dir)
    }

    #[test]
    fn verify_keeps_green_fallback_candidate_and_persists_0600_metadata() {
        let ws = make_verify_ws("fallback-keep");
        let spec_path = ws.join("tests/checkout.spec.ts");
        let original_src = "\
import { test } from '@crewkit/playright';

test('completes checkout', async ({ page }) => {
  await page.getByRole('button', { name: 'Submit' }).click();
});
";
        fs::write(&spec_path, original_src).unwrap();

        let heal = serde_json::json!({
            "schema_version": 1,
            "entries": [{
                "file": "tests/checkout.spec.ts",
                "line": 4,
                "test_line": 3,
                "test_title": "Checkout > completes checkout",
                "original_locator": "getByRole('button', { name: 'Submit' })",
                "suggestions": [
                    {
                        "locator_expr": "getByRole('button', { name: 'Wrong Submit' })",
                        "confidence": 0.94,
                        "reason": "top unverified candidate"
                    },
                    {
                        "locator_expr": "getByRole('button', { name: 'Pay Now' })",
                        "confidence": 0.86,
                        "reason": "second ranked candidate"
                    }
                ]
            }]
        });
        fs::write(
            ws.join("test-results/.playright-heal.json"),
            serde_json::to_string_pretty(&heal).unwrap(),
        )
        .unwrap();

        let mut verifier = ClosureVerifier(|req: &VerifyTargetRequest<'_>| {
            let disk = fs::read_to_string(req.spec_path).unwrap();
            assert_eq!(req.test_line, Some(3));
            if disk.contains("Pay Now") {
                VerifyOutcome {
                    passed: true,
                    duration_ms: 42,
                    error: None,
                }
            } else {
                VerifyOutcome {
                    passed: false,
                    duration_ms: 35,
                    error: Some("Element 'Wrong Submit' not found".to_string()),
                }
            }
        });

        let (summary, modified_files) = execute_fix_in_dir(
            &ws,
            &FixCmdOpts {
                path: None,
                filter_spec: None,
                apply: false,
                dry_run: false,
                verify: true,
                timeout_ms: Some(5_000),
                min_confidence: 0.75,
                json: true,
            },
            &mut verifier,
        )
        .unwrap();

        assert!(summary.applied);
        assert!(summary.verify);
        assert_eq!(modified_files, 1);
        assert_eq!(summary.verified_count, 1);
        assert_eq!(summary.verification_failed_count, 0);
        assert_eq!(summary.applied_count, 1);
        assert_eq!(summary.fixes[0].status, "verified");
        assert_eq!(summary.fixes[0].verified, Some(true));
        assert_eq!(summary.fixes[0].attempts, Some(2));
        assert_eq!(summary.fixes[0].candidate_attempts.len(), 2);
        assert!(!summary.fixes[0].candidate_attempts[0].passed);
        assert!(summary.fixes[0].candidate_attempts[1].passed);

        let final_disk = fs::read_to_string(&spec_path).unwrap();
        assert!(final_disk.contains("getByRole('button', { name: 'Pay Now' })"));

        let verified_report_file = ws.join("test-results/.playright-heal-verified.json");
        assert!(verified_report_file.is_file());
        let saved: HealReport =
            serde_json::from_str(&fs::read_to_string(&verified_report_file).unwrap()).unwrap();
        assert_eq!(saved.entries[0].verified, Some(true));
        assert_eq!(saved.entries[0].verification_attempts, Some(2));
        assert!(saved.entries[0]
            .verified_after_line
            .as_deref()
            .unwrap()
            .contains("Pay Now"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&verified_report_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
            let heal_mode = fs::metadata(ws.join("test-results/.playright-heal.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(heal_mode, 0o600);
        }

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn verify_dry_run_restores_original_bytes_after_proving_green() {
        let ws = make_verify_ws("dry-run-restore");
        let spec_path = ws.join("tests/login.spec.ts");
        let original_src = "\
import { test } from '@crewkit/playright';\r\n\
test('signs in', async ({ page }) => {\r\n\
  await page.getByTestId(\"old-signin\").click();\r\n\
});\r\n";
        fs::write(&spec_path, original_src.as_bytes()).unwrap();

        let heal = serde_json::json!({
            "schema_version": 1,
            "entries": [{
                "file": "tests/login.spec.ts",
                "line": 3,
                "test_title": "signs in",
                "original_locator": "getByTestId(\"old-signin\")",
                "suggestions": [{
                    "locator_expr": "getByTestId('new-signin')",
                    "confidence": 0.96,
                    "reason": "similar data-testid"
                }]
            }]
        });
        fs::write(
            ws.join("test-results/.playright-heal.json"),
            serde_json::to_string_pretty(&heal).unwrap(),
        )
        .unwrap();

        let mut saw_patched_on_disk = false;
        let mut verifier = ClosureVerifier(|req: &VerifyTargetRequest<'_>| {
            let disk = fs::read_to_string(req.spec_path).unwrap();
            if disk.contains("getByTestId(\"new-signin\")") {
                saw_patched_on_disk = true;
            }
            VerifyOutcome {
                passed: true,
                duration_ms: 19,
                error: None,
            }
        });

        let (summary, modified_files) = execute_fix_in_dir(
            &ws,
            &FixCmdOpts {
                path: None,
                filter_spec: None,
                apply: false,
                dry_run: true,
                verify: true,
                timeout_ms: Some(5_000),
                min_confidence: 0.75,
                json: true,
            },
            &mut verifier,
        )
        .unwrap();

        assert!(saw_patched_on_disk, "verifier must inspect staged candidate on disk");
        assert!(!summary.applied);
        assert_eq!(modified_files, 0);
        assert_eq!(summary.verified_count, 1);
        assert_eq!(summary.applied_count, 0);
        assert_eq!(summary.fixes[0].status, "verified (dry-run)");

        // Original CRLF bytes must be restored byte-for-byte on disk!
        assert_eq!(fs::read(&spec_path).unwrap(), original_src.as_bytes());
        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn verify_rolls_back_atomically_when_all_candidates_fail_or_verifier_panics() {
        let ws = make_verify_ws("rollback");
        let spec_path = ws.join("tests/broken.spec.ts");
        let original_src = "\
import { test } from '@crewkit/playright';
test('first', async ({ page }) => {
  await page.locator('#missing-a').click();
});
test('second', async ({ page }) => {
  await page.locator('#missing-b').click();
});
";
        fs::write(&spec_path, original_src.as_bytes()).unwrap();

        let heal = serde_json::json!({
            "schema_version": 1,
            "entries": [
                {
                    "file": "tests/broken.spec.ts",
                    "line": 3,
                    "test_title": "first",
                    "original_locator": "locator('#missing-a')",
                    "suggestions": [{
                        "locator_expr": "getByRole('button',\n{ name: 'First OK' })",
                        "confidence": 0.91,
                        "reason": "matched role"
                    }]
                },
                {
                    "file": "tests/broken.spec.ts",
                    "line": 6,
                    "test_title": "second",
                    "original_locator": "locator('#missing-b')",
                    "suggestions": [
                        {
                            "locator_expr": "locator('#still-bad-1')",
                            "confidence": 0.90,
                            "reason": "cand 1"
                        },
                        {
                            "locator_expr": "locator('#still-bad-2')",
                            "confidence": 0.82,
                            "reason": "cand 2"
                        }
                    ]
                }
            ]
        });
        fs::write(
            ws.join("test-results/.playright-heal.json"),
            serde_json::to_string_pretty(&heal).unwrap(),
        )
        .unwrap();

        // 1. First entry passes (even with newline inside locator_expr collapsed to single line so line 6 never shifts!),
        //    second entry fails all candidates and rolls back line 6 while preserving verified line 3!
        let mut verifier = ClosureVerifier(|req: &VerifyTargetRequest<'_>| {
            let disk = fs::read_to_string(req.spec_path).unwrap();
            let pass = req.test_title == Some("first") && disk.contains("First OK");
            VerifyOutcome {
                passed: pass,
                duration_ms: 15,
                error: (!pass).then(|| "still broken".to_string()),
            }
        });

        let (summary, _) = execute_fix_in_dir(
            &ws,
            &FixCmdOpts {
                path: None,
                filter_spec: None,
                apply: true,
                dry_run: false,
                verify: true,
                timeout_ms: Some(5_000),
                min_confidence: 0.75,
                json: true,
            },
            &mut verifier,
        )
        .unwrap();

        assert_eq!(summary.verified_count, 1);
        assert_eq!(summary.verification_failed_count, 1);
        assert_eq!(summary.fixes[0].status, "verified");
        assert_eq!(summary.fixes[1].status, "verification_failed");
        assert_eq!(summary.fixes[1].attempts, Some(2));

        let after_partial = fs::read_to_string(&spec_path).unwrap();
        assert_eq!(after_partial.lines().count(), original_src.lines().count());
        assert!(after_partial.contains("First OK"));
        assert!(after_partial.contains("await page.locator('#missing-b').click();"));
        assert!(!after_partial.contains("still-bad"));

        // 2. Reset file to original_src and simulate a panic mid-verification: RAII guard MUST restore original_src!
        fs::write(&spec_path, original_src.as_bytes()).unwrap();
        let ws_clone = ws.clone();
        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let mut panicking = ClosureVerifier(|req: &VerifyTargetRequest<'_>| {
                let staged = fs::read_to_string(req.spec_path).unwrap();
                assert!(staged.contains("First OK"), "file must be staged before panic");
                panic!("simulated verifier crash mid-flight");
            });
            let _ = execute_fix_in_dir(
                &ws_clone,
                &FixCmdOpts {
                    path: None,
                    filter_spec: None,
                    apply: true,
                    dry_run: false,
                    verify: true,
                    timeout_ms: Some(5_000),
                    min_confidence: 0.75,
                    json: true,
                },
                &mut panicking,
            );
        }));
        assert!(panic_res.is_err());
        assert_eq!(
            fs::read(&spec_path).unwrap(),
            original_src.as_bytes(),
            "SpecRollbackGuard must atomically restore original spec bytes on panic"
        );

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn build_test_title_grep_regex_escapes_metachars_and_matches_hierarchy() {
        let pat = build_test_title_grep_regex("Checkout (v2) > saves $10.00+").unwrap();
        assert_eq!(pat, r"^Checkout \(v2\)(?:\s+>\s+|\s+)saves \$10\.00\+$");
        assert!(build_test_title_grep_regex("visits [REDACTED]").is_none());
    }
}
