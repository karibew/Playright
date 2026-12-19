//! Turnkey PR & GitHub Step Summary Generator (`playright ci-summary`).
//!
//! Offline command (no `playrightd` required) that aggregates `results.json`,
//! `playright-audit.json` (plus per-test audit attachments), `.playright-visual.json`,
//! `.playright-heal.json`, and an optional `--base <base_dir>` regression diff into a
//! single redacted terminal, `--json`, or PR-ready `--markdown` report, with atomic
//! `0o600` symlink-safe `--out` and symlink/TOCTOU-safe `$GITHUB_STEP_SUMMARY` output.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::compare_cmd::{
    compare_runs, write_compare_output_0600, A11yViolationEntry, CompareOpts, CompareReport,
    SecurityFindingEntry, VisualDiffSummaryEntry,
};
use crate::fix_cmd::{
    rewrite_locator_on_line, validate_workspace_spec_path, HealEntry, HealReport, HEAL_FILENAME,
    HEAL_VERIFIED_FILENAME,
};
use crate::trace_viewer::redact_ai_prompt_secrets;

const DEFAULT_TITLE: &str = "PlayRight CI Summary";
const MAX_ARTIFACT_BYTES: u64 = 32 * 1024 * 1024; // 32 MiB safety cap

#[derive(Debug, Clone)]
pub struct CiSummaryOpts {
    pub results_dir: PathBuf,
    pub base: Option<PathBuf>,
    pub title: Option<String>,
    pub json: bool,
    pub markdown: bool,
    pub out: Option<PathBuf>,
    pub step_summary: bool,
    pub fail_on_regression: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FailedTestEntry {
    pub test_id: String,
    pub file: String,
    pub title: String,
    pub project: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TestSummarySection {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub flaky: usize,
    pub skipped: usize,
    pub duration_ms: u64,
    pub failures: Vec<FailedTestEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AuditSummarySection {
    pub a11y_violations: usize,
    pub security_findings: usize,
    pub perf_metrics: BTreeMap<String, f64>,
    pub a11y: Vec<A11yViolationEntry>,
    pub security: Vec<SecurityFindingEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct VisualSummarySection {
    pub pending_diffs: usize,
    pub items: Vec<VisualDiffSummaryEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HealSummaryItem {
    pub file: String,
    pub line: u32,
    pub end_line: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_title: Option<String>,
    pub original_locator: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_suggestion: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    #[serde(default)]
    pub verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_line: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_attempts: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HealSummarySection {
    pub entries: usize,
    #[serde(default)]
    pub verified_entries: usize,
    pub suggestions: usize,
    pub items: Vec<HealSummaryItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CiSummaryReport {
    pub title: String,
    pub results_dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_dir: Option<String>,
    pub has_regressions: bool,
    pub redacted: bool,
    pub tests: TestSummarySection,
    pub audits: AuditSummarySection,
    pub visual: VisualSummarySection,
    pub heal: HealSummarySection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparison: Option<CompareReport>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawAttachment {
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTestRecord {
    #[serde(default)]
    file: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    title_path: Vec<String>,
    #[serde(default)]
    project_name: String,
    #[serde(default)]
    engine: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    retry: usize,
    #[serde(default)]
    duration_ms: u64,
    #[serde(default)]
    error_message: Option<String>,
    #[serde(default)]
    attachments: Vec<RawAttachment>,
}

#[derive(Debug, Deserialize)]
struct RawVisualManifest {
    #[serde(default)]
    items: Vec<RawVisualItem>,
}

#[derive(Debug, Deserialize)]
struct RawVisualItem {
    #[serde(default)]
    id: String,
    #[serde(default)]
    test_title: String,
    #[serde(default)]
    file: String,
    #[serde(default)]
    project: String,
    #[serde(default)]
    expected_path: String,
    #[serde(default)]
    diff_ratio: Option<f64>,
    #[serde(default)]
    diff_pixels: Option<u64>,
    #[serde(default)]
    status: Option<String>,
}

#[derive(Debug, Clone)]
struct AggregatedTest {
    test_id: String,
    file: String,
    title: String,
    project: String,
    status: String,
    duration_ms: u64,
    flaky: bool,
    error_message: Option<String>,
}

fn read_bounded_file(path: &Path) -> Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("failed to stat artifact `{}`", path.display()))?;
    if meta.file_type().is_symlink() {
        anyhow::bail!("refusing to read symlink artifact `{}`", path.display());
    }
    if !meta.file_type().is_file() {
        anyhow::bail!("artifact `{}` is not a regular file", path.display());
    }
    if meta.len() > MAX_ARTIFACT_BYTES {
        anyhow::bail!(
            "artifact `{}` exceeds maximum size of {} bytes (got {} bytes)",
            path.display(),
            MAX_ARTIFACT_BYTES,
            meta.len()
        );
    }

    let mut open_opts = fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = open_opts
        .open(path)
        .with_context(|| format!("failed to open artifact `{}`", path.display()))?;
    let mut buf = Vec::with_capacity(meta.len().min(MAX_ARTIFACT_BYTES) as usize);
    file.take(MAX_ARTIFACT_BYTES + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("failed to read artifact `{}`", path.display()))?;
    if buf.len() as u64 > MAX_ARTIFACT_BYTES {
        anyhow::bail!(
            "artifact `{}` exceeds maximum size of {} bytes",
            path.display(),
            MAX_ARTIFACT_BYTES
        );
    }
    Ok(buf)
}

fn round2(v: f64) -> f64 {
    if !v.is_finite() {
        0.0
    } else {
        (v * 100.0).round() / 100.0
    }
}

fn round4(v: f64) -> f64 {
    if !v.is_finite() {
        0.0
    } else {
        (v * 10_000.0).round() / 10_000.0
    }
}

fn is_passing_status(s: &str) -> bool {
    matches!(s.to_ascii_lowercase().as_str(), "passed")
}

fn is_skipped_status(s: &str) -> bool {
    matches!(s.to_ascii_lowercase().as_str(), "skipped")
}

fn is_flaky_status(s: &str) -> bool {
    matches!(s.to_ascii_lowercase().as_str(), "flaky")
}

fn is_failing_status(s: &str) -> bool {
    matches!(
        s.to_ascii_lowercase().as_str(),
        "failed" | "timedout" | "timed_out" | "interrupted"
    )
}

fn canonical_test_parts(r: &RawTestRecord) -> (String, String, String, String) {
    let file = redact_ai_prompt_secrets(&r.file.replace('\\', "/"));
    let raw_title = if r.title_path.is_empty() {
        r.title.clone()
    } else {
        r.title_path.join(" › ")
    };
    let title = redact_ai_prompt_secrets(&raw_title);
    let raw_project = if !r.project_name.trim().is_empty() {
        r.project_name.trim().to_string()
    } else if !r.engine.trim().is_empty() {
        r.engine.trim().to_string()
    } else {
        "default".to_string()
    };
    let project = redact_ai_prompt_secrets(&raw_project);
    let test_id = format!("{file} :: {title} [{project}]");
    (test_id, file, title, project)
}

fn parse_results_json(raw_bytes: &[u8]) -> Result<Vec<RawTestRecord>> {
    let val: Value = serde_json::from_slice(raw_bytes).context("invalid JSON in results file")?;
    if let Some(arr) = val.get("tests").and_then(Value::as_array) {
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let rec: RawTestRecord = serde_json::from_value(item.clone())
                .context("invalid test entry in results.json")?;
            out.push(rec);
        }
        return Ok(out);
    }
    if val.is_array() {
        let records: Vec<RawTestRecord> =
            serde_json::from_value(val).context("invalid test array in results file")?;
        return Ok(records);
    }
    anyhow::bail!("results file must contain a `tests` array or be a JSON array of test records");
}

fn ingest_audit_json(
    a11y_map: &mut BTreeMap<(String, String, String), A11yViolationEntry>,
    sec_map: &mut BTreeMap<(String, String, String, String), SecurityFindingEntry>,
    perf_map: &mut BTreeMap<String, f64>,
    raw_bytes: &[u8],
    source: Option<String>,
) {
    let Ok(val) = serde_json::from_slice::<Value>(raw_bytes) else {
        return;
    };
    let safe_source = source.map(|s| redact_ai_prompt_secrets(&s));

    // 1. Accessibility violations
    if let Some(violations) = val
        .get("a11y")
        .and_then(|a| a.get("violations"))
        .and_then(Value::as_array)
    {
        for v in violations {
            let rule_id = redact_ai_prompt_secrets(
                v.get("id")
                    .or_else(|| v.get("ruleId"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .trim(),
            );
            let impact = redact_ai_prompt_secrets(
                v.get("impact")
                    .and_then(Value::as_str)
                    .unwrap_or("moderate")
                    .trim(),
            );
            let message = redact_ai_prompt_secrets(
                v.get("help")
                    .or_else(|| v.get("description"))
                    .or_else(|| v.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim(),
            );
            let key = (rule_id.clone(), impact.clone(), message.clone());
            a11y_map.entry(key).or_insert(A11yViolationEntry {
                rule_id,
                impact,
                message,
                source: safe_source.clone(),
            });
        }
    }

    // 2. Passive security findings
    if let Some(findings) = val
        .get("security")
        .and_then(|s| s.get("findings"))
        .and_then(Value::as_array)
    {
        for f in findings {
            let rule_id = redact_ai_prompt_secrets(
                f.get("id")
                    .or_else(|| f.get("ruleId"))
                    .or_else(|| f.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("security-finding")
                    .trim(),
            );
            let severity = redact_ai_prompt_secrets(
                f.get("severity")
                    .and_then(Value::as_str)
                    .unwrap_or("medium")
                    .trim(),
            );
            let message = redact_ai_prompt_secrets(
                f.get("message")
                    .or_else(|| f.get("description"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim(),
            );
            let url = f
                .get("url")
                .and_then(Value::as_str)
                .map(|u| redact_ai_prompt_secrets(u.trim()))
                .filter(|u| !u.is_empty());
            let key = (
                rule_id.clone(),
                severity.clone(),
                message.clone(),
                url.clone().unwrap_or_default(),
            );
            sec_map.entry(key).or_insert(SecurityFindingEntry {
                rule_id,
                severity,
                message,
                url,
                source: safe_source.clone(),
            });
        }
    }

    // 3. Core Web Vitals / performance metrics (keep worst / max finite value per metric)
    let perf_obj = val
        .get("perf")
        .and_then(|p| p.get("metrics").or(Some(p)))
        .and_then(Value::as_object);
    if let Some(map) = perf_obj {
        for (k, v) in map {
            if let Some(num) = v.as_f64().filter(|n| n.is_finite() && *n >= 0.0) {
                let metric = k.trim().to_string();
                let rounded = if metric.eq_ignore_ascii_case("cls") {
                    round4(num)
                } else {
                    round2(num)
                };
                perf_map
                    .entry(metric)
                    .and_modify(|existing| {
                        if rounded > *existing {
                            *existing = rounded;
                        }
                    })
                    .or_insert(rounded);
            }
        }
    }
}

fn load_tests_and_attachments(
    results_dir: &Path,
    a11y_map: &mut BTreeMap<(String, String, String), A11yViolationEntry>,
    sec_map: &mut BTreeMap<(String, String, String, String), SecurityFindingEntry>,
    perf_map: &mut BTreeMap<String, f64>,
) -> Result<TestSummarySection> {
    let (results_path, base_dir) = if results_dir.is_file() {
        (
            results_dir.to_path_buf(),
            results_dir.parent().unwrap_or_else(|| Path::new(".")),
        )
    } else {
        (results_dir.join("results.json"), results_dir)
    };

    if !results_path.exists() {
        return Ok(TestSummarySection::default());
    }

    let raw_bytes = read_bounded_file(&results_path)?;
    let records = parse_results_json(&raw_bytes)?;

    let mut by_id: BTreeMap<String, Vec<RawTestRecord>> = BTreeMap::new();
    for rec in records {
        let (test_id, _, _, _) = canonical_test_parts(&rec);
        by_id.entry(test_id).or_default().push(rec);
    }

    let canon_base = fs::canonicalize(base_dir).ok();
    let mut aggregated: Vec<AggregatedTest> = Vec::with_capacity(by_id.len());
    for (test_id, mut attempts) in by_id {
        attempts.sort_by_key(|a| a.retry);
        let saw_failure = attempts.iter().any(|a| is_failing_status(&a.status));

        // Ingest any per-test audit attachments (constrained under base_dir, symlink-safe)
        for att in attempts.iter().flat_map(|a| a.attachments.iter()) {
            let is_audit_att = att.name.to_ascii_lowercase().contains("audit")
                || att
                    .path
                    .as_deref()
                    .is_some_and(|p| p.to_ascii_lowercase().contains("audit"));
            if !is_audit_att {
                continue;
            }
            let Some(ref p) = att.path else {
                continue;
            };
            let candidate = Path::new(p);
            let resolved = if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                base_dir.join(candidate)
            };
            if fs::symlink_metadata(&resolved).is_ok_and(|m| m.file_type().is_symlink()) {
                continue;
            }
            if let Some(ref root) = canon_base {
                let Ok(canon_att) = fs::canonicalize(&resolved) else {
                    continue;
                };
                if !canon_att.starts_with(root) {
                    continue;
                }
            }
            if let Ok(bytes) = read_bounded_file(&resolved) {
                ingest_audit_json(
                    a11y_map,
                    sec_map,
                    perf_map,
                    &bytes,
                    Some(test_id.clone()),
                );
            }
        }

        let Some(final_attempt) = attempts.pop() else {
            continue;
        };
        let (_, file, title, project) = canonical_test_parts(&final_attempt);
        let status_lc = final_attempt.status.trim().to_ascii_lowercase();
        let flaky = is_flaky_status(&status_lc) || (saw_failure && is_passing_status(&status_lc));
        let error_message = final_attempt
            .error_message
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(redact_ai_prompt_secrets);

        aggregated.push(AggregatedTest {
            test_id,
            file,
            title,
            project,
            status: status_lc,
            duration_ms: final_attempt.duration_ms,
            flaky,
            error_message,
        });
    }

    let mut summary = TestSummarySection {
        total: aggregated.len(),
        ..Default::default()
    };

    for t in aggregated {
        summary.duration_ms = summary.duration_ms.saturating_add(t.duration_ms);
        if t.flaky {
            summary.flaky += 1;
        } else if is_failing_status(&t.status) {
            summary.failed += 1;
            summary.failures.push(FailedTestEntry {
                test_id: t.test_id,
                file: t.file,
                title: t.title,
                project: t.project,
                status: t.status,
                error_message: t.error_message,
            });
        } else if is_skipped_status(&t.status) {
            summary.skipped += 1;
        } else {
            summary.passed += 1;
        }
    }

    Ok(summary)
}

fn load_visual_summary(results_dir: &Path) -> VisualSummarySection {
    let manifest_path = results_dir.join(".playright-visual.json");
    let Ok(bytes) = read_bounded_file(&manifest_path) else {
        return VisualSummarySection::default();
    };
    let Ok(manifest) = serde_json::from_slice::<RawVisualManifest>(&bytes) else {
        return VisualSummarySection::default();
    };

    let mut items = Vec::new();
    for item in manifest.items {
        let status_lc = item
            .status
            .as_deref()
            .unwrap_or("pending")
            .trim()
            .to_ascii_lowercase();
        if matches!(status_lc.as_str(), "accepted" | "approved" | "rejected") {
            continue;
        }
        let id = if !item.id.trim().is_empty() {
            redact_ai_prompt_secrets(item.id.trim())
        } else if !item.expected_path.trim().is_empty() {
            redact_ai_prompt_secrets(item.expected_path.trim())
        } else {
            redact_ai_prompt_secrets(&format!("{}::{}", item.file, item.test_title))
        };
        items.push(VisualDiffSummaryEntry {
            id,
            test_title: redact_ai_prompt_secrets(item.test_title.trim()),
            file: redact_ai_prompt_secrets(&item.file.replace('\\', "/")),
            project: redact_ai_prompt_secrets(item.project.trim()),
            diff_ratio: item.diff_ratio.map(round4),
            diff_pixels: item.diff_pixels,
        });
    }

    VisualSummarySection {
        pending_diffs: items.len(),
        items,
    }
}

fn resolve_verified_suggested_line(
    workspace_root: Option<&Path>,
    entry: &HealEntry,
    chosen_locator: &str,
) -> Option<String> {
    let raw_candidate = if let Some(after) = entry
        .verified_after_line
        .as_ref()
        .filter(|s| !s.trim().is_empty())
    {
        after.clone()
    } else if let Some(ws) = workspace_root {
        let spec_path = validate_workspace_spec_path(ws, &entry.file).ok()?;
        let bytes = read_bounded_file(&spec_path).ok()?;
        let content = String::from_utf8(bytes).ok()?;
        let lines: Vec<&str> = content
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .collect();
        let idx = entry.line.saturating_sub(1) as usize;
        if entry.line < 1 || idx >= lines.len() {
            return None;
        }
        let (_, rewritten) =
            rewrite_locator_on_line(lines[idx], &entry.original_locator, chosen_locator).ok()?;
        rewritten
    } else {
        return None;
    };

    let cleaned = redact_ai_prompt_secrets(&raw_candidate.replace(['\r', '\n'], " "));
    if cleaned.trim().is_empty() || contains_redacted_placeholder(&cleaned) {
        None
    } else {
        Some(cleaned)
    }
}

fn contains_redacted_placeholder(s: &str) -> bool {
    s.contains("[REDACTED]") || s.contains("[REDACTED_")
}

fn load_heal_summary(results_dir: &Path) -> HealSummarySection {
    let heal_path = results_dir.join(HEAL_FILENAME);
    let verified_path = results_dir.join(HEAL_VERIFIED_FILENAME);

    let base_report = read_bounded_file(&heal_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<HealReport>(&b).ok());
    let verified_report = read_bounded_file(&verified_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<HealReport>(&b).ok());

    let mut report = match (base_report, verified_report) {
        (Some(mut base), Some(ver)) => {
            let mut by_key: BTreeMap<(String, u32, String), HealEntry> = BTreeMap::new();
            for v_entry in ver.entries {
                by_key.insert(
                    (
                        v_entry.file.clone(),
                        v_entry.line,
                        v_entry.original_locator.clone(),
                    ),
                    v_entry,
                );
            }
            for entry in &mut base.entries {
                let key = (
                    entry.file.clone(),
                    entry.line,
                    entry.original_locator.clone(),
                );
                if let Some(v_entry) = by_key.remove(&key) {
                    *entry = v_entry;
                }
            }
            for (_, extra) in by_key {
                base.entries.push(extra);
            }
            base
        }
        (Some(base), None) => base,
        (None, Some(ver)) => ver,
        (None, None) => return HealSummarySection::default(),
    };

    let workspace_root = std::env::current_dir()
        .ok()
        .and_then(|p| fs::canonicalize(p).ok());

    let mut suggestions_total = 0usize;
    let mut verified_entries = 0usize;
    let mut items = Vec::with_capacity(report.entries.len());
    for entry in report.entries.drain(..) {
        suggestions_total = suggestions_total.saturating_add(entry.suggestions.len());
        let verified_sugg = entry.suggestions.iter().find(|s| s.verified == Some(true));
        let is_verified = entry.verified == Some(true) || verified_sugg.is_some();
        let chosen_sugg = verified_sugg.or_else(|| entry.suggestions.first());
        let chosen_expr = entry
            .verified_locator
            .as_deref()
            .filter(|_| is_verified)
            .or_else(|| chosen_sugg.map(|s| s.locator_expr.as_str()));

        let line_1based = entry.line.max(1);
        let suggested_line = if is_verified {
            verified_entries += 1;
            chosen_expr.and_then(|expr| {
                resolve_verified_suggested_line(workspace_root.as_deref(), &entry, expr)
            })
        } else {
            None
        };

        items.push(HealSummaryItem {
            file: redact_ai_prompt_secrets(&entry.file.replace('\\', "/")),
            line: line_1based,
            end_line: line_1based,
            test_title: entry
                .test_title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(redact_ai_prompt_secrets),
            original_locator: redact_ai_prompt_secrets(&entry.original_locator),
            top_suggestion: chosen_expr.map(redact_ai_prompt_secrets),
            confidence: chosen_sugg.map(|s| round2(s.confidence)),
            verified: is_verified,
            suggested_line,
            verification_attempts: entry.verification_attempts,
        });
    }

    HealSummarySection {
        entries: items.len(),
        verified_entries,
        suggestions: suggestions_total,
        items,
    }
}

/// Build the aggregated, secret-redacted `CiSummaryReport`.
pub fn build_ci_summary(opts: &CiSummaryOpts) -> Result<CiSummaryReport> {
    if !opts.results_dir.exists() {
        anyhow::bail!(
            "results path `{}` does not exist",
            opts.results_dir.display()
        );
    }

    let base_dir = if opts.results_dir.is_file() {
        opts.results_dir
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()
    } else {
        opts.results_dir.clone()
    };

    let mut a11y_map: BTreeMap<(String, String, String), A11yViolationEntry> = BTreeMap::new();
    let mut sec_map: BTreeMap<(String, String, String, String), SecurityFindingEntry> =
        BTreeMap::new();
    let mut perf_map: BTreeMap<String, f64> = BTreeMap::new();

    let tests =
        load_tests_and_attachments(&opts.results_dir, &mut a11y_map, &mut sec_map, &mut perf_map)?;

    // Top-level playright-audit.json (if present)
    let audit_path = base_dir.join("playright-audit.json");
    if let Ok(bytes) = read_bounded_file(&audit_path) {
        ingest_audit_json(
            &mut a11y_map,
            &mut sec_map,
            &mut perf_map,
            &bytes,
            Some("playright-audit.json".to_string()),
        );
    }

    let a11y: Vec<A11yViolationEntry> = a11y_map.into_values().collect();
    let security: Vec<SecurityFindingEntry> = sec_map.into_values().collect();
    let audits = AuditSummarySection {
        a11y_violations: a11y.len(),
        security_findings: security.len(),
        perf_metrics: perf_map,
        a11y,
        security,
    };

    let visual = load_visual_summary(&base_dir);
    let heal = load_heal_summary(&base_dir);

    let comparison = if let Some(ref base_path) = opts.base {
        let mut cmp = compare_runs(&CompareOpts {
            base: base_path.clone(),
            head: opts.results_dir.clone(),
            json: false,
            markdown: false,
            out: None,
            fail_on_regression: false,
            perf_threshold_pct: 15.0,
            duration_threshold_pct: 25.0,
            min_duration_delta_ms: 100,
            ignore_flaky: false,
        })?;
        cmp.base_path = redact_ai_prompt_secrets(&cmp.base_path);
        cmp.head_path = redact_ai_prompt_secrets(&cmp.head_path);
        Some(cmp)
    } else {
        None
    };

    let has_regressions = tests.failed > 0
        || match comparison.as_ref() {
            Some(cmp) => cmp.summary.has_regressions,
            None => audits.security_findings > 0 || audits.a11y_violations > 0,
        };

    let title = redact_ai_prompt_secrets(
        opts.title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_TITLE),
    );

    Ok(CiSummaryReport {
        title,
        results_dir: redact_ai_prompt_secrets(&opts.results_dir.display().to_string()),
        base_dir: opts
            .base
            .as_ref()
            .map(|p| redact_ai_prompt_secrets(&p.display().to_string())),
        has_regressions,
        redacted: true,
        tests,
        audits,
        visual,
        heal,
        comparison,
    })
}

fn md_escape(s: &str) -> String {
    s.replace('|', "\\|").replace(['\r', '\n'], " ")
}

fn max_backtick_run(s: &str) -> usize {
    let mut max_run = 0usize;
    let mut cur = 0usize;
    for ch in s.chars() {
        if ch == '`' {
            cur += 1;
            if cur > max_run {
                max_run = cur;
            }
        } else {
            cur = 0;
        }
    }
    max_run
}

fn md_inline_code(raw: &str) -> String {
    let single_line = raw.replace(['\r', '\n'], " ");
    let fence = "`".repeat(max_backtick_run(&single_line) + 1);
    let needs_pad = single_line.starts_with('`')
        || single_line.ends_with('`')
        || single_line.starts_with(' ') && single_line.ends_with(' ');
    if needs_pad {
        format!("{fence} {single_line} {fence}")
    } else {
        format!("{fence}{single_line}{fence}")
    }
}

fn render_github_suggestion_block(code_line: &str) -> String {
    let clean = code_line.trim_end_matches(['\r', '\n']);
    let fence = "`".repeat(max_backtick_run(clean).max(2) + 1);
    format!("{fence}suggestion\n{clean}\n{fence}\n")
}

/// Render PR-ready Markdown (also appended to `$GITHUB_STEP_SUMMARY`).
pub fn render_ci_summary_markdown(report: &CiSummaryReport) -> String {
    let mut md = String::new();
    let badge = if report.has_regressions {
        "❌ Regressions Detected"
    } else {
        "✅ All Checks Passed"
    };
    md.push_str(&format!("## {} — {}\n\n", md_escape(&report.title), badge));

    // Overview table
    md.push_str("| Metric | Value |\n| --- | ---: |\n");
    md.push_str(&format!("| Total Tests | {} |\n", report.tests.total));
    md.push_str(&format!("| Passed | {} |\n", report.tests.passed));
    md.push_str(&format!("| Failed | {} |\n", report.tests.failed));
    md.push_str(&format!("| Flaky | {} |\n", report.tests.flaky));
    md.push_str(&format!("| Skipped | {} |\n", report.tests.skipped));
    md.push_str(&format!("| Duration | {} ms |\n", report.tests.duration_ms));
    md.push_str(&format!(
        "| Accessibility Violations | {} |\n",
        report.audits.a11y_violations
    ));
    md.push_str(&format!(
        "| Security Findings | {} |\n",
        report.audits.security_findings
    ));
    md.push_str(&format!(
        "| Pending Visual Diffs | {} |\n",
        report.visual.pending_diffs
    ));
    md.push_str(&format!(
        "| Self-Healing Suggestions | {} ({} entries, {} verified) |\n",
        report.heal.suggestions, report.heal.entries, report.heal.verified_entries
    ));

    // Failed tests
    if !report.tests.failures.is_empty() {
        md.push_str("\n### Failed Tests\n\n");
        md.push_str("| Test | Project | Status | Error |\n| --- | --- | --- | --- |\n");
        for f in report.tests.failures.iter().take(25) {
            let err = f.error_message.as_deref().unwrap_or("—");
            md.push_str(&format!(
                "| `{}` — {} | `{}` | `{}` | {} |\n",
                md_escape(&f.file),
                md_escape(&f.title),
                md_escape(&f.project),
                md_escape(&f.status),
                md_escape(err),
            ));
        }
    }

    // Audits (a11y, security, CWV)
    if !report.audits.a11y.is_empty()
        || !report.audits.security.is_empty()
        || !report.audits.perf_metrics.is_empty()
    {
        md.push_str("\n### Quality & Security Audits\n\n");
        if !report.audits.perf_metrics.is_empty() {
            let metrics: Vec<String> = report
                .audits
                .perf_metrics
                .iter()
                .map(|(k, v)| format!("**{}**: `{}`", md_escape(k), v))
                .collect();
            md.push_str(&format!("- **Performance:** {}\n", metrics.join(" · ")));
        }
        for v in report.audits.a11y.iter().take(15) {
            md.push_str(&format!(
                "- **[a11y/{}]** `{}` — {}\n",
                md_escape(&v.impact),
                md_escape(&v.rule_id),
                md_escape(&v.message),
            ));
        }
        for s in report.audits.security.iter().take(15) {
            let url_suffix = s
                .url
                .as_deref()
                .map(|u| format!(" (`{}`)", md_escape(u)))
                .unwrap_or_default();
            md.push_str(&format!(
                "- **[security/{}]** `{}` — {}{}\n",
                md_escape(&s.severity),
                md_escape(&s.rule_id),
                md_escape(&s.message),
                url_suffix,
            ));
        }
    }

    // Visual diffs
    if !report.visual.items.is_empty() {
        md.push_str("\n### Pending Visual Diffs\n\n");
        for item in report.visual.items.iter().take(15) {
            let ratio = item
                .diff_ratio
                .map(|r| format!(" ({:.2}% diff)", r * 100.0))
                .unwrap_or_default();
            md.push_str(&format!(
                "- `{}` [{}] — {}{}\n",
                md_escape(&item.file),
                md_escape(&item.project),
                md_escape(&item.test_title),
                ratio,
            ));
        }
    }

    // Self-healing suggestions (distinguishing live-verified patches from unverified offline heuristics)
    if !report.heal.items.is_empty() {
        md.push_str("\n### Self-Healing Locator Suggestions\n\n");
        for item in report.heal.items.iter().take(15) {
            let suggestion = item.top_suggestion.as_deref().unwrap_or("—");
            let conf = item
                .confidence
                .map(|c| format!(" ({:.0}%)", c * 100.0))
                .unwrap_or_default();
            let start_line = item.line.max(1);
            let end_line = item.end_line.max(start_line);

            if item.verified {
                md.push_str(&format!(
                    "- **[Verified PASS]** {} (`L{start_line}-L{end_line}`) — {} → {}{}\n",
                    md_inline_code(&item.file),
                    md_inline_code(&item.original_locator),
                    md_inline_code(suggestion),
                    conf,
                ));
                if let Some(ref code_line) = item.suggested_line {
                    md.push('\n');
                    md.push_str(&render_github_suggestion_block(code_line));
                    md.push('\n');
                }
            } else {
                md.push_str(&format!(
                    "- **[Unverified]** {} (`L{start_line}-L{end_line}`) — {} → {}{} _(offline suggestion; run `playright fix --verify` to verify live)_\n",
                    md_inline_code(&item.file),
                    md_inline_code(&item.original_locator),
                    md_inline_code(suggestion),
                    conf,
                ));
            }
        }
    }

    // Baseline comparison
    if let Some(ref cmp) = report.comparison {
        let s = &cmp.summary;
        md.push_str("\n### Baseline Comparison (`--base`)\n\n");
        md.push_str("| Delta | Count |\n| --- | ---: |\n");
        md.push_str(&format!("| Status Regressions | {} |\n", s.status_regressions));
        md.push_str(&format!("| Fixed Tests | {} |\n", s.fixed_tests));
        md.push_str(&format!("| Duration Regressions | {} |\n", s.duration_regressions));
        md.push_str(&format!("| New A11y Violations | {} |\n", s.new_a11y_violations));
        md.push_str(&format!(
            "| New Security Findings | {} |\n",
            s.new_security_findings
        ));
        md.push_str(&format!("| Perf Regressions | {} |\n", s.perf_regressions));
        md.push_str(&format!("| New Visual Diffs | {} |\n", s.new_visual_diffs));
        md.push_str(&format!("| Total Regressions | {} |\n", s.total_regressions));
    }

    redact_ai_prompt_secrets(&md)
}

/// Render human-friendly terminal summary.
pub fn render_ci_summary_terminal(report: &CiSummaryReport) -> String {
    let mut out = String::new();
    let status = if report.has_regressions {
        "REGRESSIONS DETECTED"
    } else {
        "PASS"
    };
    out.push_str(&format!("{} [{}]\n", report.title, status));
    out.push_str(&format!(
        "  Tests: {} total ({} passed, {} failed, {} flaky, {} skipped) in {}ms\n",
        report.tests.total,
        report.tests.passed,
        report.tests.failed,
        report.tests.flaky,
        report.tests.skipped,
        report.tests.duration_ms,
    ));
    out.push_str(&format!(
        "  Audits: {} a11y violation(s), {} security finding(s), {} perf metric(s)\n",
        report.audits.a11y_violations,
        report.audits.security_findings,
        report.audits.perf_metrics.len(),
    ));
    out.push_str(&format!(
        "  Visual: {} pending diff(s) | Heal: {} suggestion(s) across {} entry(s) ({} verified)\n",
        report.visual.pending_diffs,
        report.heal.suggestions,
        report.heal.entries,
        report.heal.verified_entries,
    ));
    if let Some(ref cmp) = report.comparison {
        out.push_str(&format!(
            "  Baseline diff: {} total regression(s), {} fixed test(s)\n",
            cmp.summary.total_regressions, cmp.summary.fixed_tests,
        ));
    }
    redact_ai_prompt_secrets(&out)
}

/// Append Markdown summary to `$GITHUB_STEP_SUMMARY` with strict symlink & TOCTOU protection.
pub fn append_step_summary_safe(path: &Path, markdown: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if fs::symlink_metadata(parent).is_ok_and(|m| m.file_type().is_symlink()) {
        anyhow::bail!(
            "refusing to write GITHUB_STEP_SUMMARY through symlink directory `{}`",
            parent.display()
        );
    }
    fs::create_dir_all(parent)?;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            anyhow::bail!(
                "refusing to append GITHUB_STEP_SUMMARY to symlink `{}`",
                path.display()
            );
        }
        if !meta.file_type().is_file() {
            anyhow::bail!(
                "refusing to append GITHUB_STEP_SUMMARY to non-regular file `{}`",
                path.display()
            );
        }
    }

    let mut open_opts = fs::OpenOptions::new();
    open_opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut f = open_opts
        .open(path)
        .with_context(|| format!("failed to open GITHUB_STEP_SUMMARY `{}`", path.display()))?;
    f.write_all(markdown.as_bytes())?;
    if !markdown.ends_with('\n') {
        f.write_all(b"\n")?;
    }
    f.flush()?;
    Ok(())
}

pub fn run_ci_summary_command(opts: CiSummaryOpts) -> Result<i32> {
    let report = build_ci_summary(&opts)?;
    let markdown = render_ci_summary_markdown(&report);

    let rendered = if opts.json {
        serde_json::to_string_pretty(&report)?
    } else if opts.markdown {
        markdown.clone()
    } else {
        render_ci_summary_terminal(&report)
    };

    if let Some(ref out_path) = opts.out {
        write_compare_output_0600(out_path, rendered.as_bytes())?;
        if opts.json {
            println!("{rendered}");
        } else {
            println!("CI summary written to: {}", out_path.display());
        }
    } else {
        print!("{rendered}");
        if !rendered.ends_with('\n') {
            println!();
        }
    }

    let step_summary_path = opts
        .step_summary
        .then(|| {
            std::env::var_os("GITHUB_STEP_SUMMARY")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .flatten();
    if let Some(summary_path) = step_summary_path {
        append_step_summary_safe(&summary_path, &markdown)?;
    }

    if opts.fail_on_regression && report.has_regressions {
        Ok(1)
    } else {
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn make_temp_dir(label: &str) -> PathBuf {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "playright-ci-summary-test-{}-{}-{seq}",
            std::process::id(),
            label
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn ci_summary_aggregates_artifacts_base_diff_and_redacts_secrets() {
        let base_dir = make_temp_dir("base");
        let head_dir = make_temp_dir("head");
        let secret = concat!("super", "secret", "123");

        fs::write(
            base_dir.join("results.json"),
            r#"{"tests":[
                {"file":"auth.spec.ts","title":"login","projectName":"chromium","status":"passed","durationMs":120},
                {"file":"cart.spec.ts","title":"checkout","projectName":"chromium","status":"passed","durationMs":200}
            ]}"#,
        )
        .unwrap();

        fs::write(
            head_dir.join("results.json"),
            format!(
                r#"{{"tests":[
                {{"file":"auth.spec.ts","title":"login","projectName":"chromium","status":"failed","durationMs":150,"errorMessage":"Request failed https://api.example.com?token={secret}"}},
                {{"file":"cart.spec.ts","title":"checkout","projectName":"chromium","status":"failed","retry":0,"durationMs":180}},
                {{"file":"cart.spec.ts","title":"checkout","projectName":"chromium","status":"passed","retry":1,"durationMs":210}}
            ]}}"#
            ),
        )
        .unwrap();

        fs::write(
            head_dir.join("playright-audit.json"),
            format!(
                r#"{{
                "a11y": {{"violations":[{{"id":"image-alt","impact":"serious","help":"Images must have alt text"}}]}},
                "security": {{"findings":[{{"id":"secret-in-url","severity":"high","message":"Token exposed","url":"https://app.example.com/?token={secret}"}}]}},
                "perf": {{"lcp": 2450.5, "cls": 0.042}}
            }}"#
            ),
        )
        .unwrap();

        fs::write(
            head_dir.join(".playright-visual.json"),
            r#"{"items":[
                {"id":"hero-chromium","test_title":"renders hero","file":"home.spec.ts","project":"chromium","diff_ratio":0.045,"diff_pixels":420,"status":"pending"},
                {"id":"nav-chromium","test_title":"renders nav","file":"home.spec.ts","project":"chromium","diff_ratio":0.02,"diff_pixels":20,"status":"accepted"},
                {"id":"footer-chromium","test_title":"renders footer","file":"home.spec.ts","project":"chromium","diff_ratio":0.01,"diff_pixels":10,"status":"approved"}
            ]}"#,
        )
        .unwrap();

        fs::write(
            head_dir.join(".playright-heal.json"),
            r#"{"schemaVersion":1,"entries":[
                {"file":"auth.spec.ts","line":18,"testTitle":"login","originalLocator":"page.locator('#old-btn')","suggestions":[
                    {"locatorExpr":"page.getByRole('button', { name: 'Sign in' })","confidence":0.94,"reason":"exact role+name match"}
                ]}
            ]}"#,
        )
        .unwrap();

        let report = build_ci_summary(&CiSummaryOpts {
            results_dir: head_dir.clone(),
            base: Some(base_dir.clone()),
            title: Some("PR #166 Verification".to_string()),
            json: true,
            markdown: false,
            out: None,
            step_summary: false,
            fail_on_regression: true,
        })
        .unwrap();

        assert!(report.has_regressions);
        assert!(report.redacted);
        assert_eq!(report.tests.total, 2);
        assert_eq!(report.tests.failed, 1);
        assert_eq!(report.tests.flaky, 1);
        assert_eq!(report.tests.passed, 0);
        assert_eq!(report.audits.a11y_violations, 1);
        assert_eq!(report.audits.security_findings, 1);
        assert_eq!(report.audits.perf_metrics.get("lcp"), Some(&2450.5));
        assert_eq!(report.visual.pending_diffs, 1);
        assert_eq!(report.heal.entries, 1);
        assert_eq!(report.heal.suggestions, 1);
        assert!(report.comparison.as_ref().unwrap().summary.has_regressions);

        let json_str = serde_json::to_string_pretty(&report).unwrap();
        let md_str = render_ci_summary_markdown(&report);
        assert!(!json_str.contains(secret), "JSON leaked secret: {json_str}");
        assert!(!md_str.contains(secret), "Markdown leaked secret: {md_str}");
        assert!(md_str.contains("PR #166 Verification"));
        assert!(md_str.contains("Self-Healing Locator Suggestions"));
        assert!(md_str.contains("Baseline Comparison"));

        let _ = fs::remove_dir_all(&base_dir);
        let _ = fs::remove_dir_all(&head_dir);
    }

    #[cfg(unix)]
    #[test]
    fn out_and_step_summary_enforce_0600_and_reject_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = make_temp_dir("symlink");
        let real_target = dir.join("real.md");
        fs::write(&real_target, "initial\n").unwrap();

        // Valid step summary append
        let summary_file = dir.join("step-summary.md");
        append_step_summary_safe(&summary_file, "## PlayRight CI Summary\n").unwrap();
        let content = fs::read_to_string(&summary_file).unwrap();
        assert!(content.contains("## PlayRight CI Summary"));
        let mode = fs::metadata(&summary_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Symlinked step summary must be rejected
        let summary_link = dir.join("summary-link.md");
        symlink(&real_target, &summary_link).unwrap();
        let err = append_step_summary_safe(&summary_link, "## Evil\n")
            .unwrap_err()
            .to_string();
        assert!(
            err.to_lowercase().contains("symlink"),
            "expected symlink error, got: {err}"
        );

        // Symlinked --out target must be rejected
        let out_link = dir.join("out-link.md");
        symlink(&real_target, &out_link).unwrap();
        let out_err = write_compare_output_0600(&out_link, b"nope")
            .unwrap_err()
            .to_string();
        assert!(
            out_err.to_lowercase().contains("symlink"),
            "expected symlink error, got: {out_err}"
        );

        // Clean --out write enforces 0o600
        let clean_out = dir.join("report.md");
        write_compare_output_0600(&clean_out, b"ok").unwrap();
        let out_mode = fs::metadata(&clean_out).unwrap().permissions().mode() & 0o777;
        assert_eq!(out_mode, 0o600);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ci_summary_renders_verified_github_suggestion_blocks_and_escapes_backticks() {
        let dir = make_temp_dir("verified-suggestions");
        fs::write(
            dir.join("results.json"),
            r#"{"tests":[
                {"file":"tests/auth.spec.ts","title":"login","projectName":"chromium","status":"failed","durationMs":110}
            ]}"#,
        )
        .unwrap();

        fs::write(
            dir.join(".playright-heal.json"),
            r#"{"schemaVersion":1,"entries":[
                {
                    "file":"tests/auth.spec.ts",
                    "line":18,
                    "testTitle":"login",
                    "originalLocator":"getByRole('button', { name: 'Submit' })",
                    "verified":true,
                    "verifiedLocator":"getByRole('button', { name: 'Sign in' })",
                    "verifiedAfterLine":"  await page.getByRole('button', { name: 'Sign in' }).click();",
                    "verificationAttempts":1,
                    "suggestions":[
                        {"locatorExpr":"getByRole('button', { name: 'Sign in' })","confidence":0.95,"reason":"role+name","verified":true}
                    ]
                },
                {
                    "file":"tests/tpl.spec.ts",
                    "line":9,
                    "testTitle":"template literal",
                    "originalLocator":"locator(`#old`)",
                    "verified":true,
                    "verifiedLocator":"getByText(`hello ``` world`)",
                    "verifiedAfterLine":"  await page.getByText(`hello ``` world`).click();",
                    "suggestions":[
                        {"locatorExpr":"getByText(`hello ``` world`)","confidence":0.91,"reason":"text","verified":true}
                    ]
                },
                {
                    "file":"tests/no-after-line.spec.ts",
                    "line":12,
                    "testTitle":"missing source line",
                    "originalLocator":"locator('#old-frag')",
                    "verified":true,
                    "verifiedLocator":"getByTestId('new-frag')",
                    "suggestions":[
                        {"locatorExpr":"getByTestId('new-frag')","confidence":0.93,"reason":"testid","verified":true}
                    ]
                },
                {
                    "file":"tests/offline.spec.ts",
                    "line":42,
                    "testTitle":"unverified",
                    "originalLocator":"locator('#legacy')",
                    "suggestions":[
                        {"locatorExpr":"getByTestId('legacy-btn')","confidence":0.84,"reason":"testid"}
                    ]
                }
            ]}"#,
        )
        .unwrap();

        let report = build_ci_summary(&CiSummaryOpts {
            results_dir: dir.clone(),
            base: None,
            title: Some("Verified Heal PR".to_string()),
            json: false,
            markdown: true,
            out: None,
            step_summary: false,
            fail_on_regression: false,
        })
        .unwrap();

        assert_eq!(report.heal.entries, 4);
        assert_eq!(report.heal.verified_entries, 3);
        assert!(report.heal.items[0].verified);
        assert_eq!(report.heal.items[0].line, 18);
        assert_eq!(report.heal.items[0].end_line, 18);
        // Verified entry without verifiedAfterLine & without readable workspace spec MUST NOT emit partial-line fragment!
        assert!(report.heal.items[2].verified);
        assert!(report.heal.items[2].suggested_line.is_none());
        assert!(!report.heal.items[3].verified);
        assert!(report.heal.items[3].suggested_line.is_none());

        let md = render_ci_summary_markdown(&report);
        assert!(
            md.contains("**[Verified PASS]** `tests/auth.spec.ts` (`L18-L18`)"),
            "missing verified badge and 1-based line range:\n{md}"
        );
        assert!(
            md.contains("```suggestion\n  await page.getByRole('button', { name: 'Sign in' }).click();\n```"),
            "missing GitHub suggestion fenced block:\n{md}"
        );
        // Triple backticks inside suggested line must escalate outer fence to 4 backticks!
        assert!(
            md.contains("````suggestion\n  await page.getByText(`hello ``` world`).click();\n````"),
            "backtick run inside suggested code must escalate fence length:\n{md}"
        );
        // Verified entry without full line must still render badge but NOT emit partial locator fence!
        assert!(md.contains("**[Verified PASS]** `tests/no-after-line.spec.ts` (`L12-L12`)"));
        assert!(!md.contains("```suggestion\ngetByTestId('new-frag')"));
        // Unverified offline suggestion must NOT emit a suggestion commit block and must show [Unverified].
        assert!(
            md.contains("**[Unverified]** `tests/offline.spec.ts` (`L42-L42`)"),
            "missing unverified badge:\n{md}"
        );
        assert!(
            !md.contains("```suggestion\ngetByTestId('legacy-btn')"),
            "unverified suggestion must not emit GitHub commit suggestion block:\n{md}"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
