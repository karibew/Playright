//! Local flake history, flake scoring, first-flaky-commit blame, and quarantine management
//! (`playright flakes` & `playright test --quarantine`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::test_runner::TestResultEvent;

const MAX_HISTORY_RUNS: usize = 200;
const SCORE_WINDOW_RUNS: usize = 20;
const READY_TO_UNQUARANTINE_STREAK: usize = 5;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
static RUN_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Subcommand, Debug, Clone)]
pub enum FlakesSubcommand {
    /// Show ranked flaky test report (default when no subcommand is given)
    Report {
        /// Maximum number of flaky tests to display
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Show all tracked tests, including 0-score stable tests
        #[arg(long)]
        all: bool,
    },
    /// Add a test ID (`[project] relative/file.spec.ts::test title`) to `.playright/quarantine.json`
    Quarantine {
        /// Canonical test ID (from `playright flakes` output)
        test_id: String,
        /// Reason for quarantining this test
        #[arg(long, default_value = "flaky")]
        reason: String,
    },
    /// Remove a test ID from `.playright/quarantine.json`
    Unquarantine {
        /// Canonical test ID to remove from quarantine
        test_id: String,
    },
    /// List currently quarantined tests
    ListQuarantine,
    /// Clear local flake history (`.playright/history.jsonl`)
    Reset,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryRunRecord {
    pub run_id: String,
    pub timestamp_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    pub tests: Vec<HistoryTestEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryTestEntry {
    pub test_id: String,
    pub file: String,
    pub title: String,
    pub engine: String,
    /// `"passed"`, `"flaky"`, `"failed"`, `"skipped"`, or `"interrupted"`
    pub status: String,
    pub retries: usize,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnosis_category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_fingerprint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct QuarantineFile {
    pub entries: BTreeMap<String, QuarantineEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuarantineEntry {
    pub reason: String,
    pub added_at_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_sha: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlakeReportEntry {
    pub test_id: String,
    pub flake_score: u8,
    pub runs: usize,
    pub passed: usize,
    pub flaky: usize,
    pub failed: usize,
    pub flips: usize,
    pub consecutive_passes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_flaky_sha: Option<String>,
    pub quarantined: bool,
    pub ready_to_unquarantine: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlakeReport {
    pub history_path: String,
    pub total_runs: usize,
    pub tracked_tests: usize,
    pub quarantined_count: usize,
    pub entries: Vec<FlakeReportEntry>,
}

/// Build a stable, project/engine-scoped workspace-relative canonical test ID:
/// `[project_or_engine] rel/path.spec.ts::suite › test`.
pub fn test_id_for(cwd: &Path, r: &TestResultEvent) -> String {
    let p = Path::new(&r.file);
    let rel_str = if let Ok(rp) = p.strip_prefix(cwd) {
        rp.to_string_lossy().replace('\\', "/")
    } else if let (Ok(c), Ok(cp)) = (cwd.canonicalize(), p.canonicalize()) {
        cp.strip_prefix(&c)
            .map(|rp| rp.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| r.file.replace('\\', "/"))
    } else {
        r.file.replace('\\', "/")
    };

    let title = if r.title_path.is_empty() {
        r.title.clone()
    } else {
        r.title_path.join(" › ")
    };

    let scope = if !r.project_name.trim().is_empty() {
        r.project_name.trim()
    } else if !r.engine.trim().is_empty() {
        r.engine.trim()
    } else {
        "default"
    };

    format!("[{scope}] {rel_str}::{title}")
}

pub fn history_path_for(cwd: &Path) -> PathBuf {
    if let Ok(env_path) = std::env::var("PLAYRIGHT_HISTORY_PATH") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    cwd.join(".playright").join("history.jsonl")
}

pub fn quarantine_path_for(cwd: &Path) -> PathBuf {
    cwd.join(".playright").join("quarantine.json")
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn git_info(cwd: &Path) -> (Option<String>, Option<String>) {
    let sha = StdCommand::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .current_dir(cwd)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());
    let branch = StdCommand::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(cwd)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());
    (sha, branch)
}

fn fingerprint_error(msg: &str) -> String {
    let first_line = msg.lines().next().unwrap_or(msg).trim();
    let mut hasher = Sha256::new();
    hasher.update(first_line.as_bytes());
    let digest = hasher.finalize();
    hex_prefix(&digest, 6)
}

fn hex_prefix(bytes: &[u8], count: usize) -> String {
    let mut out = String::with_capacity(count * 2);
    for b in bytes.iter().take(count) {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Advisory file lock (`flock`) protecting read-modify-write updates on history/quarantine files.
struct FileLockGuard {
    _file: File,
}

#[cfg(unix)]
impl Drop for FileLockGuard {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        // SAFETY: self._file is an open valid file descriptor owned by this guard.
        unsafe {
            libc::flock(self._file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn acquire_sibling_lock(target: &Path) -> Result<FileLockGuard> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    let lock_name = format!(
        ".{}.lock",
        target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("playright")
    );
    let lock_path = target.with_file_name(lock_name);
    let file = {
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        opts.open(&lock_path)
            .with_context(|| format!("failed to open lock file {}", lock_path.display()))?
    };
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        // SAFETY: `file` is a valid open descriptor.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("failed to lock {}", lock_path.display()));
        }
    }
    Ok(FileLockGuard { _file: file })
}

/// Atomic `0600` write using a unique sibling temp filename, `O_EXCL` (`create_new`),
/// `O_NOFOLLOW`, fsync, rename, and cleanup on error.
fn write_atomic_0600(path: &Path, content: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("playright");
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(
        ".{base_name}.tmp.{}.{}.{}",
        std::process::id(),
        now_millis(),
        seq
    ));

    let mut file = {
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        opts.open(&tmp)
            .with_context(|| format!("failed to create temp file {}", tmp.display()))?
    };

    let res = (|| -> Result<()> {
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
            .with_context(|| format!("failed to rename {} -> {}", tmp.display(), path.display()))?;
        Ok(())
    })();

    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

pub fn load_history(path: &Path) -> Vec<HistoryRunRecord> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<HistoryRunRecord>(l).ok())
        .collect()
}

/// Append the finished test run to `.playright/history.jsonl` (locked, auto-rotated to 200 runs).
pub fn record_run_history(cwd: &Path, results: &[TestResultEvent]) {
    if results.is_empty() {
        return;
    }
    let path = history_path_for(cwd);
    let Ok(_lock) = acquire_sibling_lock(&path) else {
        return;
    };

    let ts = now_secs();
    let ms = now_millis();
    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    let (git_sha, git_branch) = git_info(cwd);

    let tests: Vec<HistoryTestEntry> = results
        .iter()
        .map(|r| {
            let status = if r.status == "passed" && r.retry > 0 {
                "flaky".to_string()
            } else {
                r.status.clone()
            };
            HistoryTestEntry {
                test_id: test_id_for(cwd, r),
                file: r.file.clone(),
                title: r.title.clone(),
                engine: r.engine.clone(),
                status,
                retries: r.retry,
                duration_ms: r.duration_ms,
                diagnosis_category: r.diagnosis.as_ref().map(|d| d.category.as_str().to_string()),
                error_fingerprint: r.error_message.as_deref().map(fingerprint_error),
            }
        })
        .collect();

    let run = HistoryRunRecord {
        run_id: format!("run-{ms}-{}-{seq}", std::process::id()),
        timestamp_secs: ts,
        git_sha,
        git_branch,
        tests,
    };

    let mut runs = load_history(&path);
    runs.push(run);
    if runs.len() > MAX_HISTORY_RUNS {
        let excess = runs.len() - MAX_HISTORY_RUNS;
        runs.drain(0..excess);
    }

    let mut buf = String::new();
    for rec in &runs {
        if let Ok(line) = serde_json::to_string(rec) {
            buf.push_str(&line);
            buf.push('\n');
        }
    }
    let _ = write_atomic_0600(&path, buf.as_bytes());
}

pub fn load_quarantine(cwd: &Path) -> QuarantineFile {
    let path = quarantine_path_for(cwd);
    fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<QuarantineFile>(&s).ok())
        .unwrap_or_default()
}

pub fn load_quarantine_set(cwd: &Path) -> HashSet<String> {
    load_quarantine(cwd).entries.into_keys().collect()
}

fn save_quarantine_locked(path: &Path, q: &QuarantineFile) -> Result<()> {
    let json = serde_json::to_string_pretty(q)?;
    write_atomic_0600(path, format!("{json}\n").as_bytes())
}

/// Compute flake scores, first-flaky-commit blame, and unquarantine readiness from run history.
/// Aggregates multiple `--repeat-each` entries within a single run into one observation per run,
/// skips `"skipped"` and `"interrupted"` entries, and includes quarantined tests with 0 history.
pub fn compute_flake_report(
    runs: &[HistoryRunRecord],
    quarantine: &QuarantineFile,
    history_path: &Path,
) -> FlakeReport {
    struct Obs<'a> {
        status: &'static str,
        sha: Option<&'a str>,
        category: Option<&'a str>,
    }

    let mut by_test: HashMap<&str, Vec<Obs<'_>>> = HashMap::new();
    for run in runs {
        // Collapse multiple entries for the same test_id within a single run (e.g. --repeat-each)
        let mut per_run: HashMap<&str, (bool, bool, bool, Option<&str>)> = HashMap::new();
        for t in &run.tests {
            if t.status == "skipped" || t.status == "interrupted" {
                continue;
            }
            let agg = per_run
                .entry(t.test_id.as_str())
                .or_insert((false, false, false, None));
            match t.status.as_str() {
                "passed" => agg.0 = true,
                "flaky" => agg.1 = true,
                _ => agg.2 = true,
            }
            if agg.3.is_none() {
                agg.3 = t.diagnosis_category.as_deref();
            }
        }
        for (test_id, (saw_pass, saw_flaky, saw_fail, cat)) in per_run {
            let status = if saw_flaky || (saw_pass && saw_fail) {
                "flaky"
            } else if saw_fail {
                "failed"
            } else {
                "passed"
            };
            by_test.entry(test_id).or_default().push(Obs {
                status,
                sha: run.git_sha.as_deref(),
                category: cat,
            });
        }
    }

    // Ensure quarantined tests with 0 history observations still appear in the report
    for q_id in quarantine.entries.keys() {
        by_test.entry(q_id.as_str()).or_default();
    }

    let mut entries: Vec<FlakeReportEntry> = Vec::with_capacity(by_test.len());
    for (test_id, all_obs) in by_test {
        let window_start = all_obs.len().saturating_sub(SCORE_WINDOW_RUNS);
        let window = &all_obs[window_start..];

        let mut passed = 0usize;
        let mut flaky = 0usize;
        let mut failed = 0usize;
        let mut flips = 0usize;
        let mut prev_ok: Option<bool> = None;
        let mut cat_counts: BTreeMap<&str, usize> = BTreeMap::new();

        for o in window {
            let is_ok = o.status == "passed" || o.status == "flaky";
            match o.status {
                "passed" => passed += 1,
                "flaky" => flaky += 1,
                _ => failed += 1,
            }
            if let Some(prev) = prev_ok {
                if prev != is_ok {
                    flips += 1;
                }
            }
            prev_ok = Some(is_ok);
            if let Some(cat) = o.category {
                *cat_counts.entry(cat).or_insert(0) += 1;
            }
        }

        let flake_score = if window.is_empty() {
            0
        } else {
            let total = window.len();
            let flaky_rate = flaky as f64 / total as f64;
            let flip_rate = if total > 1 {
                flips as f64 / (total - 1) as f64
            } else {
                0.0
            };
            let fail_rate = failed as f64 / total as f64;
            (flaky_rate * 65.0 + flip_rate * 55.0 + fail_rate * 15.0)
                .min(100.0)
                .round() as u8
        };

        let consecutive_passes = all_obs
            .iter()
            .rev()
            .take_while(|o| o.status == "passed")
            .count();

        let mut stable_streak = 0usize;
        let mut first_flaky_sha: Option<String> = None;
        for o in &all_obs {
            if o.status == "passed" {
                stable_streak += 1;
            } else {
                if stable_streak >= 3 {
                    first_flaky_sha = o.sha.map(ToString::to_string);
                    break;
                }
                stable_streak = 0;
            }
        }

        // Deterministic tie-break: highest count, then lexicographically smallest category name
        let top_category = cat_counts
            .into_iter()
            .max_by(|(cat_a, cnt_a), (cat_b, cnt_b)| cnt_a.cmp(cnt_b).then_with(|| cat_b.cmp(cat_a)))
            .map(|(cat, _)| cat.to_string());

        let quarantined = quarantine.entries.contains_key(test_id);
        let ready_to_unquarantine =
            quarantined && consecutive_passes >= READY_TO_UNQUARANTINE_STREAK;

        entries.push(FlakeReportEntry {
            test_id: test_id.to_string(),
            flake_score,
            runs: window.len(),
            passed,
            flaky,
            failed,
            flips,
            consecutive_passes,
            top_category,
            first_flaky_sha,
            quarantined,
            ready_to_unquarantine,
        });
    }

    entries.sort_by(|a, b| {
        b.flake_score
            .cmp(&a.flake_score)
            .then_with(|| b.flaky.cmp(&a.flaky))
            .then_with(|| b.flips.cmp(&a.flips))
            .then_with(|| b.quarantined.cmp(&a.quarantined))
            .then_with(|| a.test_id.cmp(&b.test_id))
    });

    FlakeReport {
        history_path: history_path.display().to_string(),
        total_runs: runs.len(),
        tracked_tests: entries.len(),
        quarantined_count: quarantine.entries.len(),
        entries,
    }
}

pub fn run_flakes_command(
    sub: Option<FlakesSubcommand>,
    default_limit: usize,
    default_all: bool,
    json: bool,
) -> Result<i32> {
    let cwd = std::env::current_dir()?;
    match sub.unwrap_or(FlakesSubcommand::Report {
        limit: default_limit,
        all: default_all,
    }) {
        FlakesSubcommand::Report { limit, all } => {
            let hist_path = history_path_for(&cwd);
            let runs = load_history(&hist_path);
            let quarantine = load_quarantine(&cwd);
            let mut report = compute_flake_report(&runs, &quarantine, &hist_path);
            if !all {
                report
                    .entries
                    .retain(|e| e.flake_score > 0 || e.quarantined || e.failed > 0);
            }
            let total_matching = report.entries.len();
            report.entries.truncate(limit);

            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
                return Ok(0);
            }

            if report.total_runs == 0 && report.quarantined_count == 0 {
                println!(
                    "No flake history recorded yet at {}.\nRun `playright test` to start tracking flake scores.",
                    report.history_path
                );
                return Ok(0);
            }

            println!(
                "PlayRight Flake Report ({} runs tracked, {} tests, {} quarantined)",
                report.total_runs, report.tracked_tests, report.quarantined_count
            );
            if total_matching == 0 {
                println!("  All tracked tests are stable (0 flaky or failing tests).");
                return Ok(0);
            }
            if report.entries.is_empty() {
                println!("  ({total_matching} matching test(s) hidden by --limit {limit})");
                return Ok(0);
            }

            println!(
                "  {:<5} {:<7} {:<13} {:<18} {:<12} TEST",
                "SCORE", "RUNS", "P / FLK / F", "CATEGORY", "FIRST-SHA"
            );
            for e in &report.entries {
                let badge = if e.ready_to_unquarantine {
                    " [QUARANTINED - READY TO UNQUARANTINE]"
                } else if e.quarantined {
                    " [QUARANTINED]"
                } else {
                    ""
                };
                println!(
                    "  {:>3}%  {:<7} {:>2} / {:>2} / {:>2}    {:<18} {:<12} {}{}",
                    e.flake_score,
                    e.runs,
                    e.passed,
                    e.flaky,
                    e.failed,
                    e.top_category.as_deref().unwrap_or("-"),
                    e.first_flaky_sha.as_deref().unwrap_or("-"),
                    e.test_id,
                    badge
                );
            }
            Ok(0)
        }
        FlakesSubcommand::Quarantine { test_id, reason } => {
            let trimmed = test_id.trim();
            if trimmed.is_empty() {
                anyhow::bail!("test_id must not be empty");
            }
            let q_path = quarantine_path_for(&cwd);
            let _lock = acquire_sibling_lock(&q_path)?;
            let mut q = load_quarantine(&cwd);
            let (sha, _) = git_info(&cwd);
            q.entries.insert(
                trimmed.to_string(),
                QuarantineEntry {
                    reason: reason.clone(),
                    added_at_secs: now_secs(),
                    added_sha: sha,
                },
            );
            save_quarantine_locked(&q_path, &q)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "action": "quarantine",
                        "testId": trimmed,
                        "reason": reason,
                        "quarantinedCount": q.entries.len()
                    }))?
                );
            } else {
                println!("Quarantined `{trimmed}` (reason: {reason}).");
            }
            Ok(0)
        }
        FlakesSubcommand::Unquarantine { test_id } => {
            let trimmed = test_id.trim();
            if trimmed.is_empty() {
                anyhow::bail!("test_id must not be empty");
            }
            let q_path = quarantine_path_for(&cwd);
            let mut q = load_quarantine(&cwd);
            let removed = if q.entries.contains_key(trimmed) {
                let _lock = acquire_sibling_lock(&q_path)?;
                q = load_quarantine(&cwd);
                let did_remove = q.entries.remove(trimmed).is_some();
                if did_remove {
                    save_quarantine_locked(&q_path, &q)?;
                }
                did_remove
            } else {
                false
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "action": "unquarantine",
                        "testId": trimmed,
                        "removed": removed,
                        "quarantinedCount": q.entries.len()
                    }))?
                );
            } else if removed {
                println!("Removed `{trimmed}` from quarantine.");
            } else {
                println!("`{trimmed}` was not in quarantine.");
            }
            Ok(0)
        }
        FlakesSubcommand::ListQuarantine => {
            let q = load_quarantine(&cwd);
            if json {
                println!("{}", serde_json::to_string_pretty(&q)?);
                return Ok(0);
            }
            if q.entries.is_empty() {
                println!("No tests are currently quarantined.");
                return Ok(0);
            }
            println!("Quarantined tests ({}):", q.entries.len());
            for (id, entry) in &q.entries {
                println!(
                    "  - {} (reason: {}, sha: {})",
                    id,
                    entry.reason,
                    entry.added_sha.as_deref().unwrap_or("-")
                );
            }
            Ok(0)
        }
        FlakesSubcommand::Reset => {
            let hist_path = history_path_for(&cwd);
            let existed = match fs::remove_file(&hist_path) {
                Ok(()) => true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => return Err(e.into()),
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "action": "reset",
                        "removed": existed,
                        "historyPath": hist_path.display().to_string()
                    }))?
                );
            } else if existed {
                println!("Cleared flake history at {}.", hist_path.display());
            } else {
                println!("No flake history file to clear at {}.", hist_path.display());
            }
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_run(sha: &str, entries: Vec<(&str, &str, Option<&str>)>) -> HistoryRunRecord {
        HistoryRunRecord {
            run_id: format!("run-{sha}"),
            timestamp_secs: 1_700_000_000,
            git_sha: Some(sha.to_string()),
            git_branch: Some("main".to_string()),
            tests: entries
                .into_iter()
                .map(|(id, status, cat)| HistoryTestEntry {
                    test_id: id.to_string(),
                    file: "tests/app.spec.ts".to_string(),
                    title: id.to_string(),
                    engine: "chromium".to_string(),
                    status: status.to_string(),
                    retries: usize::from(status == "flaky"),
                    duration_ms: 120,
                    diagnosis_category: cat.map(ToString::to_string),
                    error_fingerprint: None,
                })
                .collect(),
        }
    }

    #[test]
    fn compute_flake_report_ranks_flaky_tests_and_identifies_first_flaky_sha() {
        let runs = vec![
            mk_run("aaa111", vec![("[chromium] a::stable", "passed", None), ("[chromium] b::flaky", "passed", None)]),
            mk_run("bbb222", vec![("[chromium] a::stable", "passed", None), ("[chromium] b::flaky", "passed", None)]),
            mk_run("ccc333", vec![("[chromium] a::stable", "passed", None), ("[chromium] b::flaky", "passed", None)]),
            mk_run("ddd444", vec![("[chromium] a::stable", "passed", None), ("[chromium] b::flaky", "flaky", Some("timing-race"))]),
            mk_run("eee555", vec![("[chromium] a::stable", "passed", None), ("[chromium] b::flaky", "failed", Some("timing-race"))]),
            mk_run("fff666", vec![("[chromium] a::stable", "passed", None), ("[chromium] b::flaky", "passed", None)]),
        ];
        let q = QuarantineFile::default();
        let report = compute_flake_report(&runs, &q, Path::new(".playright/history.jsonl"));

        assert_eq!(report.total_runs, 6);
        assert_eq!(report.entries[0].test_id, "[chromium] b::flaky");
        assert!(report.entries[0].flake_score > 20);
        assert_eq!(report.entries[0].first_flaky_sha.as_deref(), Some("ddd444"));
        assert_eq!(report.entries[0].top_category.as_deref(), Some("timing-race"));
        assert_eq!(report.entries[1].test_id, "[chromium] a::stable");
        assert_eq!(report.entries[1].flake_score, 0);
    }

    #[test]
    fn interrupted_entries_are_ignored_and_quarantined_without_history_still_appear() {
        let runs = vec![
            mk_run("r1", vec![("[chromium] t::a", "passed", None)]),
            mk_run("r2", vec![("[chromium] t::a", "interrupted", None)]),
        ];
        let mut q = QuarantineFile::default();
        q.entries.insert(
            "[webkit] t::orphan".to_string(),
            QuarantineEntry {
                reason: "flaky on safari".to_string(),
                added_at_secs: 1,
                added_sha: None,
            },
        );
        let report = compute_flake_report(&runs, &q, Path::new("h.jsonl"));
        let a = report.entries.iter().find(|e| e.test_id == "[chromium] t::a").unwrap();
        assert_eq!(a.runs, 1);
        assert_eq!(a.failed, 0);
        assert_eq!(a.flake_score, 0);

        let orphan = report.entries.iter().find(|e| e.test_id == "[webkit] t::orphan").unwrap();
        assert!(orphan.quarantined);
        assert_eq!(orphan.runs, 0);
    }

    #[test]
    fn quarantined_test_with_five_clean_passes_is_ready_to_unquarantine() {
        let runs = vec![
            mk_run("r1", vec![("[chromium] t::recovered", "passed", None)]),
            mk_run("r2", vec![("[chromium] t::recovered", "passed", None)]),
            mk_run("r3", vec![("[chromium] t::recovered", "passed", None)]),
            mk_run("r4", vec![("[chromium] t::recovered", "passed", None)]),
            mk_run("r5", vec![("[chromium] t::recovered", "passed", None)]),
        ];
        let mut q = QuarantineFile::default();
        q.entries.insert(
            "[chromium] t::recovered".to_string(),
            QuarantineEntry {
                reason: "was flaky".to_string(),
                added_at_secs: 1,
                added_sha: Some("old000".to_string()),
            },
        );
        let report = compute_flake_report(&runs, &q, Path::new("h.jsonl"));
        assert_eq!(report.entries.len(), 1);
        assert!(report.entries[0].quarantined);
        assert!(report.entries[0].ready_to_unquarantine);
        assert_eq!(report.entries[0].consecutive_passes, 5);
    }

    #[test]
    fn repeat_each_entries_in_single_run_collapse_to_one_observation() {
        let runs = vec![mk_run(
            "r1",
            vec![
                ("[chromium] t::rep", "passed", None),
                ("[chromium] t::rep", "passed", None),
                ("[chromium] t::rep", "passed", None),
                ("[chromium] t::rep", "passed", None),
                ("[chromium] t::rep", "passed", None),
            ],
        )];
        let report = compute_flake_report(&runs, &QuarantineFile::default(), Path::new("h.jsonl"));
        assert_eq!(report.entries[0].runs, 1);
        assert_eq!(report.entries[0].consecutive_passes, 1);
    }
}
