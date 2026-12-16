//! Unified Regression Diff Engine (`playright compare <base> <head>`).
//!
//! Compares two PlayRight test runs (either `test-results` directories or `results.json`
//! files) across test status, duration, WCAG accessibility, Core Web Vitals performance,
//! passive security findings, and visual diffs. Produces terminal, `--json`, and PR-ready
//! `--markdown` reports with defense-in-depth secret redaction and atomic `0600` output.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::trace_viewer::redact_ai_prompt_secrets;

static COMPARE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
const CLS_REGRESSION_DELTA: f64 = 0.05;

#[derive(Debug, Clone)]
pub struct CompareOpts {
    pub base: PathBuf,
    pub head: PathBuf,
    pub json: bool,
    pub markdown: bool,
    pub out: Option<PathBuf>,
    pub fail_on_regression: bool,
    pub perf_threshold_pct: f64,
    pub duration_threshold_pct: f64,
    pub min_duration_delta_ms: u64,
    pub ignore_flaky: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CompareSummary {
    pub base_tests: usize,
    pub head_tests: usize,
    pub status_regressions: usize,
    pub fixed_tests: usize,
    pub added_tests: usize,
    pub removed_tests: usize,
    pub flaky_transitions: usize,
    pub duration_regressions: usize,
    pub new_a11y_violations: usize,
    pub resolved_a11y_violations: usize,
    pub new_security_findings: usize,
    pub resolved_security_findings: usize,
    pub perf_regressions: usize,
    pub new_visual_diffs: usize,
    pub resolved_visual_diffs: usize,
    pub total_regressions: usize,
    pub has_regressions: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StatusChangeEntry {
    pub test_id: String,
    pub file: String,
    pub title: String,
    pub project: String,
    pub base_status: String,
    pub head_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TestPresenceEntry {
    pub test_id: String,
    pub file: String,
    pub title: String,
    pub project: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FlakyTransitionEntry {
    pub test_id: String,
    pub file: String,
    pub title: String,
    pub project: String,
    pub base_flaky: bool,
    pub head_flaky: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DurationRegressionEntry {
    pub test_id: String,
    pub file: String,
    pub title: String,
    pub project: String,
    pub base_ms: u64,
    pub head_ms: u64,
    pub delta_ms: u64,
    pub delta_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub struct A11yViolationEntry {
    pub rule_id: String,
    pub impact: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct A11yDiff {
    pub new_violations: Vec<A11yViolationEntry>,
    pub resolved_violations: Vec<A11yViolationEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub struct SecurityFindingEntry {
    pub rule_id: String,
    pub severity: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SecurityDiff {
    pub new_findings: Vec<SecurityFindingEntry>,
    pub resolved_findings: Vec<SecurityFindingEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PerfRegressionEntry {
    pub metric: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub base_value: f64,
    pub head_value: f64,
    pub delta: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_pct: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct VisualDiffSummaryEntry {
    pub id: String,
    pub test_title: String,
    pub file: String,
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_pixels: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct VisualDiff {
    pub new_diffs: Vec<VisualDiffSummaryEntry>,
    pub resolved_diffs: Vec<VisualDiffSummaryEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CompareReport {
    pub base_path: String,
    pub head_path: String,
    pub summary: CompareSummary,
    pub status_regressions: Vec<StatusChangeEntry>,
    pub fixed_tests: Vec<StatusChangeEntry>,
    pub added_tests: Vec<TestPresenceEntry>,
    pub removed_tests: Vec<TestPresenceEntry>,
    pub flaky_transitions: Vec<FlakyTransitionEntry>,
    pub duration_regressions: Vec<DurationRegressionEntry>,
    pub a11y_diff: A11yDiff,
    pub security_diff: SecurityDiff,
    pub perf_regressions: Vec<PerfRegressionEntry>,
    pub visual_diff: VisualDiff,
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

#[derive(Debug, Default)]
struct LoadedRun {
    tests: BTreeMap<String, AggregatedTest>,
    a11y: BTreeMap<(String, String, String), A11yViolationEntry>,
    security: BTreeMap<(String, String, String, String), SecurityFindingEntry>,
    perf: BTreeMap<(String, String), f64>,
    visuals: BTreeMap<String, VisualDiffSummaryEntry>,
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
    matches!(s.to_ascii_lowercase().as_str(), "passed" | "skipped")
}

fn is_failing_status(s: &str) -> bool {
    matches!(
        s.to_ascii_lowercase().as_str(),
        "failed" | "timedout" | "timed_out" | "interrupted"
    )
}

fn canonical_test_parts(r: &RawTestRecord) -> (String, String, String, String) {
    let file = r.file.replace('\\', "/");
    let title = if r.title_path.is_empty() {
        r.title.clone()
    } else {
        r.title_path.join(" › ")
    };
    let project = if !r.project_name.trim().is_empty() {
        r.project_name.trim().to_string()
    } else if !r.engine.trim().is_empty() {
        r.engine.trim().to_string()
    } else {
        "default".to_string()
    };
    let test_id = format!("{file} :: {title} [{project}]");
    (test_id, file, title, project)
}

fn parse_results_json(raw_bytes: &[u8]) -> Result<Vec<RawTestRecord>> {
    let val: Value = serde_json::from_slice(raw_bytes).context("invalid JSON in results file")?;
    if let Some(arr) = val.get("tests").and_then(Value::as_array) {
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let rec: RawTestRecord =
                serde_json::from_value(item.clone()).context("invalid test entry in results.json")?;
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

fn ingest_audit_json(run: &mut LoadedRun, raw_bytes: &[u8], source: Option<String>) {
    let Ok(val) = serde_json::from_slice::<Value>(raw_bytes) else {
        return;
    };
    let src_key = source.clone().unwrap_or_default();

    // 1. Accessibility violations
    if let Some(violations) = val
        .get("a11y")
        .and_then(|a| a.get("violations"))
        .and_then(Value::as_array)
    {
        for v in violations {
            let rule_id = v
                .get("id")
                .or_else(|| v.get("ruleId"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .trim()
                .to_string();
            let impact = v
                .get("impact")
                .and_then(Value::as_str)
                .unwrap_or("moderate")
                .trim()
                .to_ascii_lowercase();
            let raw_msg = v
                .get("help")
                .or_else(|| v.get("description"))
                .or_else(|| v.get("message"))
                .and_then(Value::as_str)
                .unwrap_or(&rule_id);
            let message = redact_ai_prompt_secrets(raw_msg);
            let key = (src_key.clone(), rule_id.clone(), impact.clone());
            run.a11y.entry(key).or_insert(A11yViolationEntry {
                rule_id,
                impact,
                message,
                source: source.clone(),
            });
        }
    }

    // 2. Security findings
    if let Some(sec) = val.get("security") {
        let findings = sec
            .get("findings")
            .or_else(|| sec.get("violations"))
            .and_then(Value::as_array);
        if let Some(list) = findings {
            for f in list {
                let rule_id = f
                    .get("id")
                    .or_else(|| f.get("ruleId"))
                    .and_then(Value::as_str)
                    .unwrap_or("security")
                    .trim()
                    .to_string();
                let severity = f
                    .get("severity")
                    .and_then(Value::as_str)
                    .unwrap_or("medium")
                    .trim()
                    .to_ascii_lowercase();
                let raw_msg = f
                    .get("message")
                    .or_else(|| f.get("description"))
                    .and_then(Value::as_str)
                    .unwrap_or(&rule_id);
                let message = redact_ai_prompt_secrets(raw_msg);
                let url = f
                    .get("url")
                    .and_then(Value::as_str)
                    .map(redact_ai_prompt_secrets);
                let dedup_detail = url.clone().unwrap_or_else(|| message.clone());
                let key = (src_key.clone(), rule_id.clone(), severity.clone(), dedup_detail);
                run.security.entry(key).or_insert(SecurityFindingEntry {
                    rule_id,
                    severity,
                    message,
                    url,
                    source: source.clone(),
                });
            }
        }
    }

    // 3. Performance CWV metrics
    if let Some(perf) = val.get("perf") {
        let metrics = perf.get("metrics").unwrap_or(perf);
        const METRIC_ALIASES: &[(&str, &[&str])] = &[
            ("lcp", &["lcpMs", "lcp"]),
            ("fcp", &["fcpMs", "fcp"]),
            ("ttfb", &["ttfbMs", "ttfb"]),
            ("cls", &["cls"]),
            ("transferBytes", &["totalTransferBytes", "transferBytes"]),
            ("scriptBytes", &["scriptBytes"]),
        ];
        for &(canonical, aliases) in METRIC_ALIASES {
            for &alias in aliases {
                if let Some(num) = metrics
                    .get(alias)
                    .and_then(Value::as_f64)
                    .filter(|n| n.is_finite() && *n >= 0.0)
                {
                    run.perf.insert((src_key.clone(), canonical.to_string()), num);
                    break;
                }
            }
        }
    }
}

fn ingest_visual_manifest(run: &mut LoadedRun, raw_bytes: &[u8]) {
    let Ok(manifest) = serde_json::from_slice::<RawVisualManifest>(raw_bytes) else {
        return;
    };
    for item in manifest.items {
        let status = item.status.as_deref().unwrap_or("pending");
        if status.eq_ignore_ascii_case("accepted") {
            continue;
        }
        let key = if !item.id.trim().is_empty() {
            item.id.clone()
        } else {
            format!(
                "{}::{}::{}::{}",
                item.file, item.test_title, item.project, item.expected_path
            )
        };
        run.visuals.insert(
            key.clone(),
            VisualDiffSummaryEntry {
                id: key,
                test_title: redact_ai_prompt_secrets(&item.test_title),
                file: item.file.replace('\\', "/"),
                project: item.project,
                diff_ratio: item.diff_ratio.filter(|v| v.is_finite()),
                diff_pixels: item.diff_pixels,
            },
        );
    }
}

fn read_regular_file(path: &Path) -> Option<Vec<u8>> {
    if !path.is_file()
        || fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
    {
        return None;
    }
    fs::read(path).ok()
}

fn load_run(path: &Path) -> Result<LoadedRun> {
    if !path.exists() {
        anyhow::bail!("compare path does not exist: {}", path.display());
    }
    let mut run = LoadedRun::default();
    let mut loaded_any = false;
    let mut seen_audits: HashSet<PathBuf> = HashSet::new();

    if path.is_file() {
        let bytes = fs::read(path)
            .with_context(|| format!("failed to read results file `{}`", path.display()))?;
        let records = parse_results_json(&bytes)?;
        aggregate_tests(&mut run, records);
        return Ok(run);
    }

    let dir_canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());

    // 1. Load <dir>/results.json if present.
    let results_path = path.join("results.json");
    let mut attachment_audits: Vec<(Option<String>, PathBuf)> = Vec::new();
    if results_path.is_file() {
        let bytes = fs::read(&results_path)
            .with_context(|| format!("failed to read `{}`", results_path.display()))?;
        let records = parse_results_json(&bytes)?;
        for rec in &records {
            let (test_id, _, _, _) = canonical_test_parts(rec);
            for att in &rec.attachments {
                let is_audit = att.name == "playright-audit"
                    || att
                        .path
                        .as_deref()
                        .is_some_and(|p| p.ends_with("playright-audit.json"));
                if let Some(p) = att.path.as_deref().filter(|_| is_audit) {
                    let candidate = PathBuf::from(p);
                    let resolved = if candidate.is_absolute() {
                        candidate
                    } else {
                        path.join(candidate)
                    };
                    attachment_audits.push((Some(test_id.clone()), resolved));
                }
            }
        }
        aggregate_tests(&mut run, records);
        loaded_any = true;
    }

    // 2. Load root <dir>/playright-audit.json if present.
    let root_audit = path.join("playright-audit.json");
    if let Some(bytes) = read_regular_file(&root_audit) {
        ingest_audit_json(&mut run, &bytes, None);
        if let Ok(c) = fs::canonicalize(&root_audit) {
            seen_audits.insert(c);
        }
        loaded_any = true;
    }

    // 3. Load per-test attachment audits contained inside <dir>.
    for (src, att_path) in attachment_audits {
        if fs::symlink_metadata(&att_path).is_ok_and(|m| m.file_type().is_symlink()) {
            continue;
        }
        let Ok(canon) = fs::canonicalize(&att_path) else {
            continue;
        };
        if !canon.starts_with(&dir_canon) || !seen_audits.insert(canon.clone()) {
            continue;
        }
        if let Ok(bytes) = fs::read(&canon) {
            ingest_audit_json(&mut run, &bytes, src);
            loaded_any = true;
        }
    }

    // 4. Scan 1-level subdirectories for <dir>/<subdir>/playright-audit.json.
    if let Ok(entries) = fs::read_dir(path) {
        let mut subdirs: Vec<(String, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() && !ft.is_symlink() {
                let name = entry.file_name().to_string_lossy().to_string();
                subdirs.push((name, entry.path().join("playright-audit.json")));
            }
        }
        subdirs.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, audit_path) in subdirs {
            if !audit_path.is_file()
                || fs::symlink_metadata(&audit_path).is_ok_and(|m| m.file_type().is_symlink())
            {
                continue;
            }
            let Ok(canon) = fs::canonicalize(&audit_path) else {
                continue;
            };
            if !canon.starts_with(&dir_canon) || !seen_audits.insert(canon.clone()) {
                continue;
            }
            if let Ok(bytes) = fs::read(&canon) {
                ingest_audit_json(&mut run, &bytes, Some(name));
                loaded_any = true;
            }
        }
    }

    // 5. Load <dir>/.playright-visual.json if present.
    let visual_path = path.join(".playright-visual.json");
    if let Some(bytes) = read_regular_file(&visual_path) {
        ingest_visual_manifest(&mut run, &bytes);
        loaded_any = true;
    }

    if !loaded_any {
        anyhow::bail!(
            "no PlayRight artifacts found in `{}` (expected results.json, playright-audit.json, or .playright-visual.json)",
            path.display()
        );
    }
    Ok(run)
}

fn aggregate_tests(run: &mut LoadedRun, records: Vec<RawTestRecord>) {
    let mut grouped: BTreeMap<String, Vec<RawTestRecord>> = BTreeMap::new();
    for rec in records {
        let (test_id, _, _, _) = canonical_test_parts(&rec);
        grouped.entry(test_id).or_default().push(rec);
    }
    for (test_id, mut attempts) in grouped {
        attempts.sort_by_key(|a| a.retry);
        let saw_fail = attempts.iter().any(|a| is_failing_status(&a.status));
        let Some(last) = attempts.pop() else { continue };
        let (_, file, title, project) = canonical_test_parts(&last);
        let flaky = saw_fail && last.status.eq_ignore_ascii_case("passed");
        let error_message = last
            .error_message
            .as_deref()
            .map(redact_ai_prompt_secrets);
        run.tests.insert(
            test_id.clone(),
            AggregatedTest {
                test_id,
                file,
                title,
                project,
                status: last.status,
                duration_ms: last.duration_ms,
                flaky,
                error_message,
            },
        );
    }
}

pub fn compare_runs(opts: &CompareOpts) -> Result<CompareReport> {
    if !opts.perf_threshold_pct.is_finite() || opts.perf_threshold_pct < 0.0 {
        anyhow::bail!("--perf-threshold-pct must be a finite non-negative number");
    }
    if !opts.duration_threshold_pct.is_finite() || opts.duration_threshold_pct < 0.0 {
        anyhow::bail!("--duration-threshold-pct must be a finite non-negative number");
    }

    let base = load_run(&opts.base)?;
    let head = load_run(&opts.head)?;

    let mut status_regressions = Vec::new();
    let mut fixed_tests = Vec::new();
    let mut added_tests = Vec::new();
    let mut removed_tests = Vec::new();
    let mut flaky_transitions = Vec::new();
    let mut duration_regressions = Vec::new();

    for (id, h) in &head.tests {
        match base.tests.get(id) {
            None => {
                added_tests.push(TestPresenceEntry {
                    test_id: h.test_id.clone(),
                    file: h.file.clone(),
                    title: h.title.clone(),
                    project: h.project.clone(),
                    status: h.status.clone(),
                });
            }
            Some(b) => {
                if b.flaky != h.flaky {
                    flaky_transitions.push(FlakyTransitionEntry {
                        test_id: h.test_id.clone(),
                        file: h.file.clone(),
                        title: h.title.clone(),
                        project: h.project.clone(),
                        base_flaky: b.flaky,
                        head_flaky: h.flaky,
                    });
                }

                let skip_flaky = opts.ignore_flaky && (b.flaky || h.flaky);
                if is_passing_status(&b.status) && is_failing_status(&h.status) && !skip_flaky {
                    status_regressions.push(StatusChangeEntry {
                        test_id: h.test_id.clone(),
                        file: h.file.clone(),
                        title: h.title.clone(),
                        project: h.project.clone(),
                        base_status: b.status.clone(),
                        head_status: h.status.clone(),
                        error_message: h.error_message.clone(),
                    });
                } else if is_failing_status(&b.status) && h.status.eq_ignore_ascii_case("passed") {
                    fixed_tests.push(StatusChangeEntry {
                        test_id: h.test_id.clone(),
                        file: h.file.clone(),
                        title: h.title.clone(),
                        project: h.project.clone(),
                        base_status: b.status.clone(),
                        head_status: h.status.clone(),
                        error_message: None,
                    });
                }

                if b.status.eq_ignore_ascii_case("passed")
                    && h.status.eq_ignore_ascii_case("passed")
                    && !skip_flaky
                    && b.duration_ms > 0
                    && h.duration_ms > b.duration_ms
                {
                    let delta_ms = h.duration_ms - b.duration_ms;
                    let raw_pct = (delta_ms as f64 / b.duration_ms as f64) * 100.0;
                    if raw_pct.is_finite()
                        && delta_ms >= opts.min_duration_delta_ms
                        && raw_pct >= opts.duration_threshold_pct
                    {
                        duration_regressions.push(DurationRegressionEntry {
                            test_id: h.test_id.clone(),
                            file: h.file.clone(),
                            title: h.title.clone(),
                            project: h.project.clone(),
                            base_ms: b.duration_ms,
                            head_ms: h.duration_ms,
                            delta_ms,
                            delta_pct: round2(raw_pct),
                        });
                    }
                }
            }
        }
    }

    for (id, b) in &base.tests {
        if !head.tests.contains_key(id) {
            removed_tests.push(TestPresenceEntry {
                test_id: b.test_id.clone(),
                file: b.file.clone(),
                title: b.title.clone(),
                project: b.project.clone(),
                status: b.status.clone(),
            });
        }
    }

    // A11y diff
    let new_violations: Vec<A11yViolationEntry> = head
        .a11y
        .iter()
        .filter(|(k, _)| !base.a11y.contains_key(*k))
        .map(|(_, v)| v.clone())
        .collect();
    let resolved_violations: Vec<A11yViolationEntry> = base
        .a11y
        .iter()
        .filter(|(k, _)| !head.a11y.contains_key(*k))
        .map(|(_, v)| v.clone())
        .collect();

    // Security diff
    let new_findings: Vec<SecurityFindingEntry> = head
        .security
        .iter()
        .filter(|(k, _)| !base.security.contains_key(*k))
        .map(|(_, v)| v.clone())
        .collect();
    let resolved_findings: Vec<SecurityFindingEntry> = base
        .security
        .iter()
        .filter(|(k, _)| !head.security.contains_key(*k))
        .map(|(_, v)| v.clone())
        .collect();

    // Performance regressions
    let mut perf_regressions = Vec::new();
    let all_perf_keys: BTreeSet<(String, String)> = head.perf.keys().cloned().collect();
    for key in all_perf_keys {
        let (Some(&base_val), Some(&head_val)) = (base.perf.get(&key), head.perf.get(&key)) else {
            continue;
        };
        if !base_val.is_finite() || !head_val.is_finite() || head_val <= base_val {
            continue;
        }
        let (src, metric) = key;
        let source = (!src.is_empty()).then_some(src);
        let delta = head_val - base_val;
        if metric == "cls" {
            if delta >= CLS_REGRESSION_DELTA {
                let delta_pct = if base_val > 0.0 {
                    Some(round2((delta / base_val) * 100.0))
                } else {
                    None
                };
                perf_regressions.push(PerfRegressionEntry {
                    metric,
                    source,
                    base_value: round4(base_val),
                    head_value: round4(head_val),
                    delta: round4(delta),
                    delta_pct,
                });
            }
        } else if base_val > 0.0 {
            let pct = (delta / base_val) * 100.0;
            if pct.is_finite() && pct >= opts.perf_threshold_pct {
                perf_regressions.push(PerfRegressionEntry {
                    metric,
                    source,
                    base_value: round2(base_val),
                    head_value: round2(head_val),
                    delta: round2(delta),
                    delta_pct: Some(round2(pct)),
                });
            }
        }
    }

    // Visual diffs
    let new_diffs: Vec<VisualDiffSummaryEntry> = head
        .visuals
        .iter()
        .filter(|(k, _)| !base.visuals.contains_key(*k))
        .map(|(_, v)| v.clone())
        .collect();
    let resolved_diffs: Vec<VisualDiffSummaryEntry> = base
        .visuals
        .iter()
        .filter(|(k, _)| !head.visuals.contains_key(*k))
        .map(|(_, v)| v.clone())
        .collect();

    let total_regressions = status_regressions.len()
        + duration_regressions.len()
        + new_violations.len()
        + new_findings.len()
        + perf_regressions.len()
        + new_diffs.len();

    let summary = CompareSummary {
        base_tests: base.tests.len(),
        head_tests: head.tests.len(),
        status_regressions: status_regressions.len(),
        fixed_tests: fixed_tests.len(),
        added_tests: added_tests.len(),
        removed_tests: removed_tests.len(),
        flaky_transitions: flaky_transitions.len(),
        duration_regressions: duration_regressions.len(),
        new_a11y_violations: new_violations.len(),
        resolved_a11y_violations: resolved_violations.len(),
        new_security_findings: new_findings.len(),
        resolved_security_findings: resolved_findings.len(),
        perf_regressions: perf_regressions.len(),
        new_visual_diffs: new_diffs.len(),
        resolved_visual_diffs: resolved_diffs.len(),
        total_regressions,
        has_regressions: total_regressions > 0,
    };

    Ok(CompareReport {
        base_path: opts.base.display().to_string(),
        head_path: opts.head.display().to_string(),
        summary,
        status_regressions,
        fixed_tests,
        added_tests,
        removed_tests,
        flaky_transitions,
        duration_regressions,
        a11y_diff: A11yDiff {
            new_violations,
            resolved_violations,
        },
        security_diff: SecurityDiff {
            new_findings,
            resolved_findings,
        },
        perf_regressions,
        visual_diff: VisualDiff {
            new_diffs,
            resolved_diffs,
        },
    })
}

fn md_escape_cell(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ").replace('\r', "")
}

pub fn render_markdown_report(report: &CompareReport) -> String {
    let s = &report.summary;
    let status_badge = if s.has_regressions {
        format!("❌ **{} regression(s) detected**", s.total_regressions)
    } else {
        "✅ **No regressions detected**".to_string()
    };

    let mut out = String::new();
    out.push_str("## PlayRight Regression Comparison\n\n");
    out.push_str(&format!("{status_badge}\n\n"));
    out.push_str("| Metric | Count |\n|---|---:|\n");
    out.push_str(&format!("| Tests (base → head) | {} → {} |\n", s.base_tests, s.head_tests));
    out.push_str(&format!("| Status regressions | {} |\n", s.status_regressions));
    out.push_str(&format!("| Fixed tests | {} |\n", s.fixed_tests));
    out.push_str(&format!("| Duration regressions | {} |\n", s.duration_regressions));
    out.push_str(&format!("| New a11y violations | {} |\n", s.new_a11y_violations));
    out.push_str(&format!("| New security findings | {} |\n", s.new_security_findings));
    out.push_str(&format!("| Perf regressions | {} |\n", s.perf_regressions));
    out.push_str(&format!("| New visual diffs | {} |\n", s.new_visual_diffs));

    if !report.status_regressions.is_empty() {
        out.push_str("\n### Status Regressions\n\n| Test | Transition | Error |\n|---|---|---|\n");
        for r in &report.status_regressions {
            let err = r.error_message.as_deref().unwrap_or("-");
            out.push_str(&format!(
                "| `{}` | {} → {} | {} |\n",
                md_escape_cell(&r.test_id),
                md_escape_cell(&r.base_status),
                md_escape_cell(&r.head_status),
                md_escape_cell(err)
            ));
        }
    }

    if !report.fixed_tests.is_empty() {
        out.push_str("\n### Fixed Tests\n\n");
        for f in &report.fixed_tests {
            out.push_str(&format!("- `{}` ({} → {})\n", f.test_id, f.base_status, f.head_status));
        }
    }

    if !report.duration_regressions.is_empty() {
        out.push_str("\n### Duration Regressions\n\n| Test | Base | Head | Delta |\n|---|---:|---:|---:|\n");
        for d in &report.duration_regressions {
            out.push_str(&format!(
                "| `{}` | {}ms | {}ms | +{}ms (+{:.2}%) |\n",
                md_escape_cell(&d.test_id),
                d.base_ms,
                d.head_ms,
                d.delta_ms,
                d.delta_pct
            ));
        }
    }

    if !report.perf_regressions.is_empty() {
        out.push_str("\n### Performance Regressions\n\n| Metric | Base | Head | Delta |\n|---|---:|---:|---:|\n");
        for p in &report.perf_regressions {
            let delta_str = match p.delta_pct {
                Some(pct) => format!("+{} (+{:.2}%)", p.delta, pct),
                None => format!("+{}", p.delta),
            };
            out.push_str(&format!(
                "| `{}` | {} | {} | {} |\n",
                md_escape_cell(&p.metric),
                p.base_value,
                p.head_value,
                delta_str
            ));
        }
    }

    if !report.a11y_diff.new_violations.is_empty() {
        out.push_str("\n### New Accessibility Violations\n\n| Rule | Impact | Message |\n|---|---|---|\n");
        for v in &report.a11y_diff.new_violations {
            out.push_str(&format!(
                "| `{}` | {} | {} |\n",
                md_escape_cell(&v.rule_id),
                md_escape_cell(&v.impact),
                md_escape_cell(&v.message)
            ));
        }
    }

    if !report.security_diff.new_findings.is_empty() {
        out.push_str("\n### New Security Findings\n\n| Rule | Severity | Message |\n|---|---|---|\n");
        for f in &report.security_diff.new_findings {
            out.push_str(&format!(
                "| `{}` | {} | {} |\n",
                md_escape_cell(&f.rule_id),
                md_escape_cell(&f.severity),
                md_escape_cell(&f.message)
            ));
        }
    }

    if !report.visual_diff.new_diffs.is_empty() {
        out.push_str("\n### New Visual Diffs\n\n| Test | Project | Diff Ratio |\n|---|---|---:|\n");
        for v in &report.visual_diff.new_diffs {
            let ratio = v
                .diff_ratio
                .map(|r| format!("{:.2}%", r * 100.0))
                .unwrap_or_else(|| "-".to_string());
            out.push_str(&format!(
                "| `{}` | {} | {} |\n",
                md_escape_cell(&v.test_title),
                md_escape_cell(&v.project),
                ratio
            ));
        }
    }

    out
}

pub fn render_terminal_report(report: &CompareReport) -> String {
    let s = &report.summary;
    let mut out = String::new();
    out.push_str(&format!(
        "PlayRight Compare — base: {} test(s), head: {} test(s)\n",
        s.base_tests, s.head_tests
    ));
    if s.has_regressions {
        out.push_str(&format!("  ✘ {} regression(s) detected\n", s.total_regressions));
    } else {
        out.push_str("  ✓ No regressions detected\n");
    }
    out.push_str(&format!(
        "  Status: {} regressed, {} fixed, {} added, {} removed, {} flaky transition(s)\n",
        s.status_regressions, s.fixed_tests, s.added_tests, s.removed_tests, s.flaky_transitions
    ));
    out.push_str(&format!(
        "  Quality: {} duration, {} perf, {} a11y, {} security, {} visual regression(s)\n",
        s.duration_regressions,
        s.perf_regressions,
        s.new_a11y_violations,
        s.new_security_findings,
        s.new_visual_diffs
    ));
    for r in &report.status_regressions {
        out.push_str(&format!(
            "  [status] {} ({} → {})\n",
            r.test_id, r.base_status, r.head_status
        ));
    }
    for d in &report.duration_regressions {
        out.push_str(&format!(
            "  [duration] {}: {}ms → {}ms (+{}ms / +{:.2}%)\n",
            d.test_id, d.base_ms, d.head_ms, d.delta_ms, d.delta_pct
        ));
    }
    for p in &report.perf_regressions {
        out.push_str(&format!(
            "  [perf] {}: {} → {} (+{})\n",
            p.metric, p.base_value, p.head_value, p.delta
        ));
    }
    for v in &report.a11y_diff.new_violations {
        out.push_str(&format!(
            "  [a11y] [{}] {}: {}\n",
            v.impact, v.rule_id, v.message
        ));
    }
    for f in &report.security_diff.new_findings {
        out.push_str(&format!(
            "  [security] [{}] {}: {}\n",
            f.severity, f.rule_id, f.message
        ));
    }
    for v in &report.visual_diff.new_diffs {
        out.push_str(&format!(
            "  [visual] [{}] {} ({})\n",
            v.project, v.test_title, v.file
        ));
    }
    out
}

/// Atomically write output with `0o600` permissions, rejecting symlinked parent dirs or targets.
pub fn write_compare_output_0600(path: &Path, content: &[u8]) -> Result<()> {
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

    let seq = COMPARE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("compare-report");
    let tmp_path = parent.join(format!(".tmp-cmp-{}-{seq}-{fname}", std::process::id()));

    let mut open_opts = fs::OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.mode(0o600);
    }
    let write_res: Result<()> = (|| {
        let mut f = open_opts.open(&tmp_path)?;
        f.write_all(content)?;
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

pub fn run_compare_command(opts: CompareOpts) -> Result<i32> {
    let report = compare_runs(&opts)?;

    let rendered = if opts.json {
        serde_json::to_string_pretty(&report)?
    } else if opts.markdown {
        render_markdown_report(&report)
    } else {
        render_terminal_report(&report)
    };

    if let Some(ref out_path) = opts.out {
        write_compare_output_0600(out_path, rendered.as_bytes())?;
        if opts.json {
            println!("{rendered}");
        } else {
            println!("Comparison report written to: {}", out_path.display());
        }
    } else {
        print!("{rendered}");
        if !rendered.ends_with('\n') {
            println!();
        }
    }

    if opts.fail_on_regression && report.summary.has_regressions {
        Ok(1)
    } else {
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_temp_dir(name: &str) -> PathBuf {
        let seq = COMPARE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("pr-cmp-{name}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn compare_detects_status_duration_a11y_security_perf_visual_and_redacts_secrets() {
        let base_dir = mk_temp_dir("base");
        let head_dir = mk_temp_dir("head");

        fs::write(
            base_dir.join("results.json"),
            r#"{
              "tests": [
                { "file": "tests/a.spec.ts", "title": "login", "projectName": "chromium", "status": "passed", "durationMs": 200 },
                { "file": "tests/b.spec.ts", "title": "checkout", "projectName": "chromium", "status": "failed", "durationMs": 300 },
                { "file": "tests/c.spec.ts", "title": "slow", "projectName": "chromium", "status": "passed", "durationMs": 200 },
                { "file": "tests/z.spec.ts", "title": "zero-base", "projectName": "chromium", "status": "passed", "durationMs": 0 }
              ]
            }"#,
        )
        .unwrap();
        fs::write(
            head_dir.join("results.json"),
            r#"{
              "tests": [
                { "file": "tests/a.spec.ts", "title": "login", "projectName": "chromium", "status": "failed", "durationMs": 250, "errorMessage": "401 Bearer secret_tok_999 https://app.test?token=my_secret_123" },
                { "file": "tests/b.spec.ts", "title": "checkout", "projectName": "chromium", "status": "passed", "durationMs": 280 },
                { "file": "tests/c.spec.ts", "title": "slow", "projectName": "chromium", "status": "passed", "durationMs": 450 },
                { "file": "tests/z.spec.ts", "title": "zero-base", "projectName": "chromium", "status": "passed", "durationMs": 500 }
              ]
            }"#,
        )
        .unwrap();

        fs::write(
            base_dir.join("playright-audit.json"),
            r#"{
              "a11y": { "violations": [] },
              "security": { "findings": [] },
              "perf": { "metrics": { "lcpMs": 1000, "cls": 0.02 } }
            }"#,
        )
        .unwrap();
        fs::write(
            head_dir.join("playright-audit.json"),
            r#"{
              "a11y": { "violations": [{ "id": "color-contrast", "impact": "serious", "help": "Low contrast" }] },
              "security": { "findings": [{ "id": "secret-in-url", "severity": "high", "message": "Leak https://app.test?api_key=leak999", "url": "https://app.test?token=tok888" }] },
              "perf": { "metrics": { "lcpMs": 1500, "cls": 0.12 } }
            }"#,
        )
        .unwrap();

        fs::write(
            base_dir.join(".playright-visual.json"),
            r#"{ "version": 1, "generated_at_ms": 1, "workspace_root": "/tmp", "items": [] }"#,
        )
        .unwrap();
        fs::write(
            head_dir.join(".playright-visual.json"),
            r#"{
              "version": 1, "generated_at_ms": 2, "workspace_root": "/tmp",
              "items": [{ "id": "vis1", "test_title": "home", "file": "tests/a.spec.ts", "project": "desktop-dark-chromium", "expected_path": "a.webp", "diff_ratio": 0.08, "diff_pixels": 42, "status": "pending" }]
            }"#,
        )
        .unwrap();

        let report = compare_runs(&CompareOpts {
            base: base_dir.clone(),
            head: head_dir.clone(),
            json: true,
            markdown: false,
            out: None,
            fail_on_regression: true,
            perf_threshold_pct: 15.0,
            duration_threshold_pct: 25.0,
            min_duration_delta_ms: 100,
            ignore_flaky: false,
        })
        .expect("compare runs");

        assert!(report.summary.has_regressions);
        assert_eq!(report.summary.status_regressions, 1);
        assert_eq!(report.summary.fixed_tests, 1);
        // `zero-base` (base_ms == 0) is safely skipped without NaN/Inf; only `slow` regresses.
        assert_eq!(report.summary.duration_regressions, 1);
        assert_eq!(report.duration_regressions[0].delta_ms, 250);
        assert_eq!(report.summary.new_a11y_violations, 1);
        assert_eq!(report.summary.new_security_findings, 1);
        assert_eq!(report.summary.perf_regressions, 2); // lcp + cls
        assert_eq!(report.summary.new_visual_diffs, 1);

        let json_str = serde_json::to_string_pretty(&report).unwrap();
        assert!(!json_str.contains("secret_tok_999"));
        assert!(!json_str.contains("my_secret_123"));
        assert!(!json_str.contains("leak999"));
        assert!(!json_str.contains("tok888"));

        let md = render_markdown_report(&report);
        assert!(md.contains("PlayRight Regression Comparison"));
        assert!(md.contains("Status Regressions"));
        assert!(md.contains("color-contrast"));
        assert!(!md.contains("my_secret_123"));

        let _ = fs::remove_dir_all(&base_dir);
        let _ = fs::remove_dir_all(&head_dir);
    }

    #[test]
    fn write_compare_output_0600_enforces_mode_and_rejects_symlinks() {
        let dir = mk_temp_dir("out0600");
        let out_file = dir.join("compare.md");
        write_compare_output_0600(&out_file, b"# Report\n").expect("write report");
        assert_eq!(fs::read(&out_file).unwrap(), b"# Report\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&out_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            let victim = dir.join("victim.txt");
            fs::write(&victim, b"safe").unwrap();
            let link = dir.join("sym.md");
            std::os::unix::fs::symlink(&victim, &link).unwrap();
            assert!(write_compare_output_0600(&link, b"pwn").is_err());
            assert_eq!(fs::read(&victim).unwrap(), b"safe");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
