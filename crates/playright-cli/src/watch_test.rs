//! Sub-200ms impact-aware watch runner (`playright test --watch`).
//!
//! Keeps `playrightd` warm, watches workspace source & spec files on a 50ms cadence (40ms
//! multi-file save coalescing debounce), resolves impacted specs in milliseconds via `impact.rs`
//! (direct spec diff + cached transitive static import graph + runtime `visitedRoutes`), cancels
//! obsolete in-flight child runs immediately by exact child PID, and supports interactive TTY
//! controls (`a`, `i`, `f`, `u`, `q`) with an RAII terminal-mode restoration guard.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use playright_daemon::config::RuntimePaths;
use playright_protocol::EngineKind;
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command as TokioCommand};
use tokio::sync::mpsc;

use crate::impact::{
    self, impact_map_has_route_coverage, impact_map_path_for, load_impact_map, ImpactMap,
    ImportGraphCache,
};
use crate::test_runner::TestCmdOpts;

pub const POLL_INTERVAL_MS: u64 = 50;
pub const DEBOUNCE_MS: u64 = 40;
const CANCEL_GRACE_MS: u64 = 150;

const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    "out",
    "coverage",
    ".cache",
    ".playright",
    "test-results",
    "playwright-report",
    "blob-report",
    "__screenshots__",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".turbo",
];

const SKIP_FILE_NAMES: &[&str] = &[
    ".playright-heal.json",
    ".playright-visual.json",
    "playright-audit.json",
    ".last-run.json",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchFilterMode {
    Impacted,
    All,
    FailedOnly,
}

impl WatchFilterMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Impacted => "impacted-only",
            Self::All => "all specs",
            Self::FailedOnly => "failed-only",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchKeyCmd {
    RunAll,
    ToggleImpacted,
    RunFailed,
    UpdateSnapshots,
    Quit,
}

pub fn parse_watch_key_byte(byte: u8, is_tty: bool) -> Option<WatchKeyCmd> {
    match byte {
        b'a' | b'A' => Some(WatchKeyCmd::RunAll),
        b'i' | b'I' => Some(WatchKeyCmd::ToggleImpacted),
        b'f' | b'F' => Some(WatchKeyCmd::RunFailed),
        b'u' | b'U' => Some(WatchKeyCmd::UpdateSnapshots),
        b'q' | b'Q' => Some(WatchKeyCmd::Quit),
        // Ctrl+C (0x03) or Ctrl+D (0x04) in cbreak/raw terminal mode
        0x03 | 0x04 if is_tty => Some(WatchKeyCmd::Quit),
        _ => None,
    }
}

fn is_ignored_dir_name(name: &str) -> bool {
    SKIP_DIRS.contains(&name)
        || name.starts_with(".playright")
        || name.ends_with("-snapshots")
}

fn is_ignored_file_name(name: &str) -> bool {
    SKIP_FILE_NAMES.contains(&name)
        || name.starts_with(".playright")
        || name.starts_with(".impact-map.")
        || name.starts_with(".last-run.")
        || name.ends_with(".tmp")
}

pub fn is_watched_file(path: &Path) -> bool {
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if is_ignored_file_name(file_name) {
        return false;
    }
    if matches!(
        file_name,
        "bun.lock" | "yarn.lock" | "pnpm-lock.yaml" | "package-lock.json"
    ) {
        return true;
    }
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext,
        "ts" | "tsx"
            | "mts"
            | "cts"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "json"
            | "css"
            | "scss"
            | "sass"
            | "less"
            | "html"
            | "vue"
            | "svelte"
    )
}

pub fn is_spec_file(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    if !matches!(
        ext,
        "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs"
    ) {
        return false;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name.contains(".spec.") || name.contains(".test.")
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn insert_skip_path_variants(set: &mut HashSet<PathBuf>, cwd: &Path, raw: &Path) {
    let joined = normalize_lexical_path(&if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        cwd.join(raw)
    });
    if let Ok(canon) = fs::canonicalize(&joined) {
        set.insert(canon);
    }
    if let Ok(canon_cwd) = fs::canonicalize(cwd) {
        if !raw.is_absolute() {
            set.insert(normalize_lexical_path(&canon_cwd.join(raw)));
        }
    }
    set.insert(joined);
}

/// Build the complete set of artifact/report/vault paths to exclude from file watching
/// so a test run can never trigger an infinite re-run loop.
pub fn build_watch_skip_paths(cwd: &Path, opts: &TestCmdOpts) -> HashSet<PathBuf> {
    let mut skip = HashSet::new();
    for default_dir in [
        "test-results",
        "playwright-report",
        "blob-report",
        ".playright",
        "__screenshots__",
    ] {
        insert_skip_path_variants(&mut skip, cwd, Path::new(default_dir));
    }
    if let Some(ref out) = opts.output_dir {
        insert_skip_path_variants(&mut skip, cwd, Path::new(out));
    }
    if let Some(ref imap) = opts.impact_map {
        insert_skip_path_variants(&mut skip, cwd, imap);
    }
    if let Some(ref mdir) = opts.mock_dir {
        insert_skip_path_variants(&mut skip, cwd, mdir);
    }
    for env_key in [
        "PLAYWRIGHT_HTML_REPORT",
        "PLAYWRIGHT_JSON_OUTPUT_NAME",
        "PLAYWRIGHT_JUNIT_OUTPUT_NAME",
        "PLAYWRIGHT_BLOB_OUTPUT_DIR",
        "PLAYWRIGHT_BLOB_OUTPUT_FILE",
        "PLAYRIGHT_IMPACT_MAP",
    ] {
        if let Ok(val) = std::env::var(env_key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                insert_skip_path_variants(&mut skip, cwd, Path::new(trimmed));
            }
        }
    }
    skip
}

pub fn snapshot_mtimes(
    root: &Path,
    extra_skip_paths: &HashSet<PathBuf>,
) -> HashMap<PathBuf, SystemTime> {
    let mut map = HashMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if extra_skip_paths.contains(&p) {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if let Some(s) = entry.file_name().to_str() {
                    if is_ignored_dir_name(s) {
                        continue;
                    }
                }
                stack.push(p);
            } else if ft.is_file() && is_watched_file(&p) {
                if let Ok(meta) = entry.metadata() {
                    if let Ok(mtime) = meta.modified() {
                        map.insert(p, mtime);
                    }
                }
            }
        }
    }
    map
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileDelta {
    pub modified_or_added: Vec<PathBuf>,
    pub deleted: Vec<PathBuf>,
}

impl FileDelta {
    pub fn is_empty(&self) -> bool {
        self.modified_or_added.is_empty() && self.deleted.is_empty()
    }

    pub fn merge_from(&mut self, newer: FileDelta) {
        let mut mod_set: BTreeSet<PathBuf> = self.modified_or_added.drain(..).collect();
        let mut del_set: BTreeSet<PathBuf> = self.deleted.drain(..).collect();

        for p in newer.modified_or_added {
            del_set.remove(&p);
            mod_set.insert(p);
        }
        for p in newer.deleted {
            mod_set.remove(&p);
            del_set.insert(p);
        }

        self.modified_or_added = mod_set.into_iter().collect();
        self.deleted = del_set.into_iter().collect();
    }

    pub fn sample_rel(&self, cwd: &Path) -> String {
        self.modified_or_added
            .first()
            .or_else(|| self.deleted.first())
            .map(|p| {
                p.strip_prefix(cwd)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .unwrap_or_else(|| "files".to_string())
    }
}

pub fn detect_file_delta(
    prev: &HashMap<PathBuf, SystemTime>,
    curr: &HashMap<PathBuf, SystemTime>,
) -> FileDelta {
    let mut modified_or_added = Vec::new();
    for (p, mtime) in curr {
        match prev.get(p) {
            Some(old) if old == mtime => {}
            _ => modified_or_added.push(p.clone()),
        }
    }
    let mut deleted = Vec::new();
    for p in prev.keys() {
        if !curr.contains_key(p) {
            deleted.push(p.clone());
        }
    }
    modified_or_added.sort();
    deleted.sort();
    FileDelta {
        modified_or_added,
        deleted,
    }
}

pub async fn snapshot_mtimes_async(
    root: PathBuf,
    extra_skip: HashSet<PathBuf>,
) -> HashMap<PathBuf, SystemTime> {
    tokio::task::spawn_blocking(move || snapshot_mtimes(&root, &extra_skip))
        .await
        .unwrap_or_default()
}

fn split_target_path_and_line(raw: &str) -> (&str, Option<u32>) {
    if let Some((before, after)) = raw.rsplit_once(':') {
        if !before.is_empty() && !after.is_empty() && after.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(line) = after.parse::<u32>() {
                // Guard Windows drive letters like `C:\foo`
                if !(before.len() == 1 && before.as_bytes()[0].is_ascii_alphabetic()) {
                    return (before, Some(line));
                }
            }
        }
    }
    (raw, None)
}

/// Extract candidate spec files from the in-memory `mtime` snapshot, scoped to `base_targets`
/// when explicit CLI targets were supplied. Zero extra filesystem syscalls when `base_targets` is empty.
pub fn candidate_specs_from_snapshot(
    cwd: &Path,
    snapshot: &HashMap<PathBuf, SystemTime>,
    base_targets: &[String],
) -> Vec<PathBuf> {
    let canon_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut specs: Vec<PathBuf> = snapshot
        .keys()
        .filter(|p| is_spec_file(p))
        .cloned()
        .collect();

    if !base_targets.is_empty() {
        let mut allowed_files: HashSet<PathBuf> = HashSet::new();
        let mut allowed_dirs: Vec<PathBuf> = Vec::new();
        for raw in base_targets {
            let (path_part, _) = split_target_path_and_line(raw);
            let p = Path::new(path_part);
            let joined = if p.is_absolute() {
                p.to_path_buf()
            } else {
                cwd.join(p)
            };
            let canon = fs::canonicalize(&joined).unwrap_or_else(|_| canon_cwd.join(p));
            if joined.is_dir() || canon.is_dir() {
                allowed_dirs.push(joined);
                allowed_dirs.push(canon);
            } else {
                allowed_files.insert(joined);
                allowed_files.insert(canon);
            }
        }
        specs.retain(|sp| {
            let canon_sp = fs::canonicalize(sp).unwrap_or_else(|_| sp.clone());
            allowed_files.contains(sp)
                || allowed_files.contains(&canon_sp)
                || allowed_dirs
                    .iter()
                    .any(|d| sp.starts_with(d) || canon_sp.starts_with(d))
        });
    }

    specs.sort();
    specs.dedup();
    specs
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LastRunStateProbe {
    #[serde(default)]
    failed_tests: Vec<serde_json::Value>,
}

pub fn count_last_failed(results_dir: &Path) -> usize {
    let Ok(raw) = fs::read_to_string(results_dir.join(".last-run.json")) else {
        return 0;
    };
    serde_json::from_str::<LastRunStateProbe>(&raw)
        .map(|s| s.failed_tests.len())
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchRunPlan {
    Skip {
        banner: String,
    },
    RunSpecs {
        targets: Vec<String>,
        banner: String,
    },
    RunLastFailed {
        banner: String,
    },
    RunAll {
        banner: String,
    },
}

/// Pure, deterministic impact-aware watch planner.
#[allow(clippy::too_many_arguments)]
pub fn plan_watch_run(
    cwd: &Path,
    repo_root: &Path,
    base_targets: &[String],
    mode: WatchFilterMode,
    delta: &FileDelta,
    candidate_specs: &[PathBuf],
    impact_map: &ImpactMap,
    import_cache: &mut ImportGraphCache,
    last_failed_count: usize,
) -> WatchRunPlan {
    let sample = delta.sample_rel(cwd);

    match mode {
        WatchFilterMode::All => {
            return WatchRunPlan::RunAll {
                banner: format!(
                    "[playright watch] [mode: all] Change detected ({sample}) — running all specs…"
                ),
            };
        }
        WatchFilterMode::FailedOnly => {
            if last_failed_count > 0 {
                return WatchRunPlan::RunLastFailed {
                    banner: format!(
                        "[playright watch] [mode: failed-only] Change detected ({sample}) — re-running {last_failed_count} failed test(s)…"
                    ),
                };
            }
        }
        WatchFilterMode::Impacted => {}
    }

    let mut changed_paths: Vec<PathBuf> =
        Vec::with_capacity(delta.modified_or_added.len() + delta.deleted.len());
    changed_paths.extend(delta.modified_or_added.iter().cloned());
    changed_paths.extend(delta.deleted.iter().cloned());

    let started = Instant::now();
    let sel = impact::select_watch_impacted_specs(
        cwd,
        repo_root,
        &changed_paths,
        impact_map,
        candidate_specs,
        import_cache,
    );
    import_cache.evict_deleted(&delta.deleted, cwd, repo_root);
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;

    if let Some(ref trigger) = sel.global_trigger {
        return WatchRunPlan::RunAll {
            banner: format!(
                "[playright watch] Global config changed ({trigger}) — running full suite ({} spec(s))…",
                candidate_specs.len()
            ),
        };
    }

    // Preserve explicit `file:line` filters when a CLI target carried `:line`.
    let mut line_map: HashMap<PathBuf, u32> = HashMap::new();
    for raw in base_targets {
        let (path_part, line_opt) = split_target_path_and_line(raw);
        if let Some(ln) = line_opt {
            let p = Path::new(path_part);
            let joined = if p.is_absolute() {
                p.to_path_buf()
            } else {
                cwd.join(p)
            };
            line_map.insert(fs::canonicalize(&joined).unwrap_or(joined), ln);
        }
    }

    let canon_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut targets: Vec<String> = Vec::new();
    let mut reason_lines: Vec<String> = Vec::new();

    for spec in &sel.selected {
        if !spec.is_file() {
            continue;
        }
        let canon_spec = fs::canonicalize(spec).unwrap_or_else(|_| spec.clone());
        let rel = spec
            .strip_prefix(cwd)
            .or_else(|_| canon_spec.strip_prefix(&canon_cwd))
            .unwrap_or(spec)
            .to_string_lossy()
            .replace('\\', "/");
        let target_arg = match line_map.get(&canon_spec).or_else(|| line_map.get(spec)) {
            Some(ln) => format!("{rel}:{ln}"),
            None => rel.clone(),
        };
        if !targets.contains(&target_arg) {
            targets.push(target_arg);
            let why = sel
                .reasons
                .get(spec)
                .map(|v| v.join("; "))
                .unwrap_or_else(|| "impacted".to_string());
            reason_lines.push(format!("  • {rel} ({why})"));
        }
    }

    if !targets.is_empty() {
        let mut banner = format!(
            "[playright watch] Impacted: {}/{} spec(s) selected in {:.1}ms",
            targets.len(),
            candidate_specs.len(),
            elapsed_ms
        );
        for line in reason_lines.iter().take(8) {
            banner.push('\n');
            banner.push_str(line);
        }
        if reason_lines.len() > 8 {
            banner.push_str(&format!(
                "\n  • … and {} more spec(s)",
                reason_lines.len() - 8
            ));
        }
        return WatchRunPlan::RunSpecs { targets, banner };
    }

    // Only standalone spec file(s) were deleted and no surviving spec imported them.
    if delta.modified_or_added.is_empty()
        && !delta.deleted.is_empty()
        && delta.deleted.iter().all(|p| is_spec_file(p))
    {
        return WatchRunPlan::Skip {
            banner: format!(
                "[playright watch] Spec deleted ({sample}); no dependent specs impacted."
            ),
        };
    }

    // Safe fallback when neither static imports nor `.playright/impact-map.json` matched.
    if !impact_map_has_route_coverage(impact_map) {
        WatchRunPlan::RunAll {
            banner: format!(
                "[playright watch] No impact mapping yet for {sample} (cold impact cache) — running full suite to populate impact map…"
            ),
        }
    } else if last_failed_count > 0 {
        WatchRunPlan::RunLastFailed {
            banner: format!(
                "[playright watch] No import/route match for {sample} — re-running {last_failed_count} last-failed test(s) (press 'a' for full suite)…"
            ),
        }
    } else {
        WatchRunPlan::RunAll {
            banner: format!(
                "[playright watch] No import/route match for {sample} — running full suite fallback…"
            ),
        }
    }
}

/// Convert `TestCmdOpts` into argv flags for spawning a child `playright test` process.
pub fn build_child_test_args(opts: &TestCmdOpts) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(eng) = opts.engine_override {
        args.push("--engine".to_string());
        args.push(
            match eng {
                EngineKind::Chromium => "chromium",
                EngineKind::WebKit => "webkit",
                EngineKind::IosSafari => "ios-safari",
            }
            .to_string(),
        );
    }
    if opts.json {
        args.push("--json".to_string());
    }
    if let Some(ms) = opts.timeout_ms {
        args.push("--timeout".to_string());
        args.push(ms.to_string());
    }

    args.push("test".to_string());

    if let Some(ref cfg) = opts.config {
        args.push("--config".to_string());
        args.push(cfg.clone());
    }
    if let Some(w) = opts.workers {
        args.push("--workers".to_string());
        args.push(w.to_string());
    }
    if let Some(ref g) = opts.grep {
        args.push(format!("--grep={g}"));
    }
    if let Some(ref gi) = opts.grep_invert {
        args.push(format!("--grep-invert={gi}"));
    }
    if let Some(ref p) = opts.project {
        args.push(format!("--project={p}"));
    }
    if let Some(ref r) = opts.reporter {
        args.push(format!("--reporter={r}"));
    }
    if opts.update_snapshots {
        args.push("--update-snapshots".to_string());
    }
    if let Some(ret) = opts.retries {
        args.push("--retries".to_string());
        args.push(ret.to_string());
    }
    if let Some(rep) = opts.repeat_each {
        args.push("--repeat-each".to_string());
        args.push(rep.to_string());
    }
    if opts.forbid_only {
        args.push("--forbid-only".to_string());
    }
    if let Some(ref out) = opts.output_dir {
        args.push("--output".to_string());
        args.push(out.clone());
    }
    if let Some(mf) = opts.max_failures {
        args.push("--max-failures".to_string());
        args.push(mf.to_string());
    }
    if let Some(gt) = opts.global_timeout {
        args.push("--global-timeout".to_string());
        args.push(gt.to_string());
    }
    if opts.pass_with_no_tests {
        args.push("--pass-with-no-tests".to_string());
    }
    if opts.fail_on_flaky_tests {
        args.push("--fail-on-flaky-tests".to_string());
    }
    if opts.last_failed {
        args.push("--last-failed".to_string());
    }
    if let Some(ref oc) = opts.only_changed {
        args.push(format!("--only-changed={oc}"));
    }
    if opts.debug {
        args.push("--debug".to_string());
    }
    if let Some(ref aud) = opts.audit {
        args.push(format!("--audit={aud}"));
    }
    if opts.quarantine {
        args.push("--quarantine".to_string());
    }
    if opts.impacted {
        args.push("--impacted".to_string());
        if let Some(ref b) = opts.impact_base {
            args.push("--base".to_string());
            args.push(b.clone());
        }
    }
    if let Some(ref imap) = opts.impact_map {
        args.push("--impact-map".to_string());
        args.push(imap.to_string_lossy().to_string());
    }
    if let Some(ref mm) = opts.mock_mode {
        args.push(format!("--mock={mm}"));
    }
    if let Some(ref md) = opts.mock_dir {
        args.push("--mock-dir".to_string());
        args.push(md.to_string_lossy().to_string());
    }
    if let Some(ref mx) = opts.matrix {
        args.push(format!("--matrix={mx}"));
    }
    if !opts.targets.is_empty() {
        args.push("--".to_string());
        args.extend(opts.targets.iter().cloned());
    }
    args
}

/// Terminate an active `tokio::process::Child` strictly by its exact child PID / handle
/// (`SIGTERM` -> bounded grace -> `SIGKILL`) and always reap (`wait()`) so zero zombies remain.
pub async fn terminate_and_reap_child(child: &mut Child, grace_ms: u64) {
    if let Ok(Some(_)) = child.try_wait() {
        return;
    }
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        if let Ok(raw_pid) = libc::pid_t::try_from(pid) {
            if raw_pid > 0 {
                unsafe {
                    libc::kill(raw_pid, libc::SIGTERM);
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = child.start_kill();
    }

    if tokio::time::timeout(Duration::from_millis(grace_ms), child.wait())
        .await
        .is_ok()
    {
        return;
    }

    let _ = child.start_kill();
    let _ = child.wait().await;
}

struct ActiveChildRun {
    child: Child,
    pid: Option<u32>,
    suppressed: Arc<AtomicBool>,
    stdout_pump: Option<tokio::task::JoinHandle<()>>,
    stderr_pump: Option<tokio::task::JoinHandle<()>>,
}

impl ActiveChildRun {
    fn spawn(
        exe_path: &Path,
        cwd: &Path,
        paths: &RuntimePaths,
        opts: &TestCmdOpts,
    ) -> Result<Self> {
        let args = build_child_test_args(opts);
        let mut cmd = TokioCommand::new(exe_path);
        cmd.args(&args)
            .current_dir(cwd)
            .env("PLAYRIGHT_RUNTIME_DIR", &paths.runtime_dir)
            .env("PLAYWRIGHT_HTML_OPEN", "never")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .context("failed to spawn child `playright test` process")?;
        let pid = child.id();
        let suppressed = Arc::new(AtomicBool::new(false));

        let stdout_pipe = child.stdout.take();
        let sup_out = Arc::clone(&suppressed);
        let stdout_pump = stdout_pipe.map(|pipe| {
            tokio::spawn(async move {
                let mut lines = BufReader::new(pipe).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !sup_out.load(Ordering::Relaxed) {
                        let mut out = std::io::stdout();
                        let _ = writeln!(out, "{line}").and_then(|()| out.flush());
                    }
                }
            })
        });

        let stderr_pipe = child.stderr.take();
        let sup_err = Arc::clone(&suppressed);
        let stderr_pump = stderr_pipe.map(|pipe| {
            tokio::spawn(async move {
                let mut lines = BufReader::new(pipe).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !sup_err.load(Ordering::Relaxed) {
                        let mut err = std::io::stderr();
                        let _ = writeln!(err, "{line}").and_then(|()| err.flush());
                    }
                }
            })
        });

        Ok(Self {
            child,
            pid,
            suppressed,
            stdout_pump,
            stderr_pump,
        })
    }

    fn pid_display(&self) -> String {
        self.pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "unknown".to_string())
    }

    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.child.wait().await
    }

    async fn drain_pumps(&mut self) {
        if let Some(h) = self.stdout_pump.take() {
            let _ = tokio::time::timeout(Duration::from_millis(250), h).await;
        }
        if let Some(h) = self.stderr_pump.take() {
            let _ = tokio::time::timeout(Duration::from_millis(250), h).await;
        }
    }

    async fn cancel_and_reap(&mut self) {
        self.suppressed.store(true, Ordering::Relaxed);
        terminate_and_reap_child(&mut self.child, CANCEL_GRACE_MS).await;
        if let Some(h) = self.stdout_pump.take() {
            h.abort();
            let _ = h.await;
        }
        if let Some(h) = self.stderr_pump.take() {
            h.abort();
            let _ = h.await;
        }
    }
}

/// RAII terminal raw/cbreak-mode guard (`!ICANON & !ECHO`, preserving `ISIG` so `Ctrl+C` works
/// natively) that unconditionally restores `termios` on exit, error, signal, or panic unwind.
#[cfg(unix)]
pub struct TerminalModeGuard {
    fd: libc::c_int,
    orig: libc::termios,
    active: bool,
}

#[cfg(unix)]
impl TerminalModeGuard {
    pub fn enter_cbreak_if_tty(fd: libc::c_int) -> Option<Self> {
        unsafe {
            if libc::isatty(fd) != 1 {
                return None;
            }
            let mut orig: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut orig) != 0 {
                return None;
            }
            let mut raw = orig;
            raw.c_lflag &= !(libc::ICANON | libc::ECHO);
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(fd, libc::TCSANOW, &raw) != 0 {
                return None;
            }
            Some(Self {
                fd,
                orig,
                active: true,
            })
        }
    }
}

#[cfg(unix)]
impl Drop for TerminalModeGuard {
    fn drop(&mut self) {
        if self.active {
            unsafe {
                libc::tcsetattr(self.fd, libc::TCSANOW, &self.orig);
            }
            self.active = false;
        }
    }
}

struct StdinKeyReader {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl StdinKeyReader {
    fn spawn(is_tty: bool) -> (Self, mpsc::UnboundedReceiver<WatchKeyCmd>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let stop = Arc::new(AtomicBool::new(false));

        #[cfg(unix)]
        let handle = {
            let stop_flag = Arc::clone(&stop);
            Some(std::thread::spawn(move || {
                while !stop_flag.load(Ordering::Relaxed) {
                    let mut pfd = libc::pollfd {
                        fd: libc::STDIN_FILENO,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let rc = unsafe { libc::poll(&mut pfd, 1, 50) };
                    if rc < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                    if rc == 0 {
                        continue;
                    }
                    if (pfd.revents & libc::POLLIN) != 0 {
                        let mut byte = 0u8;
                        let n = unsafe {
                            libc::read(
                                libc::STDIN_FILENO,
                                (&mut byte as *mut u8).cast::<libc::c_void>(),
                                1,
                            )
                        };
                        if n <= 0 {
                            // EOF on non-TTY stdin (e.g. `Stdio::null()`): stop reading stdin
                            // without exiting the file-watch loop.
                            break;
                        }
                        if let Some(cmd) = parse_watch_key_byte(byte, is_tty) {
                            if tx.send(cmd).is_err() {
                                break;
                            }
                            if cmd == WatchKeyCmd::Quit {
                                break;
                            }
                        }
                    } else if (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
                        break;
                    }
                }
            }))
        };

        #[cfg(not(unix))]
        let handle = {
            let _ = (is_tty, tx);
            None
        };

        (Self { stop, handle }, rx)
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for StdinKeyReader {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct CachedImpactMapLoader {
    path: PathBuf,
    last_mtime: Option<SystemTime>,
    cached: ImpactMap,
}

impl CachedImpactMapLoader {
    fn new(path: PathBuf) -> Self {
        let last_mtime = fs::metadata(&path).ok().and_then(|m| m.modified().ok());
        let cached = load_impact_map(&path);
        Self {
            path,
            last_mtime,
            cached,
        }
    }

    fn get(&mut self) -> &ImpactMap {
        let current_mtime = fs::metadata(&self.path)
            .ok()
            .and_then(|m| m.modified().ok());
        if current_mtime != self.last_mtime {
            self.cached = load_impact_map(&self.path);
            self.last_mtime = current_mtime;
        }
        &self.cached
    }
}

fn print_watch_controls_hint(is_tty: bool, mode: WatchFilterMode) {
    if is_tty {
        eprintln!(
            "[playright watch] Waiting for changes ({}) — keys: [a] all • [i] toggle impacted/all • [f] failed • [u] update snapshots • [q] quit",
            mode.label()
        );
    } else {
        eprintln!(
            "[playright watch] Waiting for file changes ({})…",
            mode.label()
        );
    }
}

pub async fn run_watch_test_loop(paths: &RuntimePaths, mut base_opts: TestCmdOpts) -> Result<i32> {
    let cwd = std::env::current_dir()?;
    let exe_path =
        std::env::current_exe().context("failed to resolve current playright executable")?;
    let repo_root = impact::resolve_repo_root_once(&cwd);
    base_opts.suppress_html_open = true;

    let extra_skip = build_watch_skip_paths(&cwd, &base_opts);
    let results_dir = match base_opts.output_dir.as_deref() {
        Some(dir) => {
            let p = Path::new(dir);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                cwd.join(p)
            }
        }
        None => cwd.join("test-results"),
    };
    let impact_map_path = impact_map_path_for(&cwd, base_opts.impact_map.as_deref());
    let mut impact_loader = CachedImpactMapLoader::new(impact_map_path);
    let mut import_cache = ImportGraphCache::new();

    #[cfg(unix)]
    let tty_guard = TerminalModeGuard::enter_cbreak_if_tty(libc::STDIN_FILENO);
    #[cfg(unix)]
    let is_tty = tty_guard.is_some();
    #[cfg(not(unix))]
    let is_tty = false;

    let (mut key_reader, mut key_rx) = StdinKeyReader::spawn(is_tty);

    #[cfg(unix)]
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("failed to register SIGTERM handler")?;

    let mut mode = if base_opts.last_failed {
        WatchFilterMode::FailedOnly
    } else {
        WatchFilterMode::Impacted
    };
    let mut last_active_targets = base_opts.targets.clone();

    eprintln!(
        "\n[playright watch] Watching {} for changes (Ctrl+C{} to exit)…",
        cwd.display(),
        if is_tty { " or 'q'" } else { "" }
    );

    // Snapshot watched files BEFORE launching the initial run so any save made while the
    // initial run is in progress is caught immediately.
    let mut prev = snapshot_mtimes_async(cwd.clone(), extra_skip.clone()).await;

    let initial_opts = base_opts.clone();
    // Clear one-shot filters after the initial run so subsequent file saves don't get stuck.
    base_opts.last_failed = false;
    base_opts.only_changed = None;
    base_opts.impacted = false;

    let mut active_run: Option<ActiveChildRun> =
        match ActiveChildRun::spawn(&exe_path, &cwd, paths, &initial_opts) {
            Ok(run) => Some(run),
            Err(err) => {
                eprintln!("[playright watch] Error: {err:#}");
                print_watch_controls_hint(is_tty, mode);
                None
            }
        };

    let mut accumulated_delta = FileDelta::default();
    let mut debounce_deadline: Option<tokio::time::Instant> = None;
    let mut poll_interval = tokio::time::interval(Duration::from_millis(POLL_INTERVAL_MS));
    poll_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume immediate first tick
    poll_interval.tick().await;

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                if let Some(mut run) = active_run.take() {
                    run.cancel_and_reap().await;
                }
                key_reader.shutdown();
                #[cfg(unix)]
                drop(tty_guard);
                eprintln!("\n[playright watch] Stopped.");
                return Ok(0);
            }
            _ = async {
                #[cfg(unix)]
                {
                    let _ = sigterm.recv().await;
                }
                #[cfg(not(unix))]
                {
                    std::future::pending::<()>().await;
                }
            } => {
                if let Some(mut run) = active_run.take() {
                    run.cancel_and_reap().await;
                }
                key_reader.shutdown();
                #[cfg(unix)]
                drop(tty_guard);
                eprintln!("\n[playright watch] Stopped.");
                return Ok(0);
            }
            Some(cmd) = key_rx.recv() => {
                match cmd {
                    WatchKeyCmd::Quit => {
                        if let Some(mut run) = active_run.take() {
                            run.cancel_and_reap().await;
                        }
                        key_reader.shutdown();
                        #[cfg(unix)]
                        drop(tty_guard);
                        eprintln!("\n[playright watch] Stopped.");
                        return Ok(0);
                    }
                    WatchKeyCmd::ToggleImpacted => {
                        mode = match mode {
                            WatchFilterMode::Impacted => WatchFilterMode::All,
                            WatchFilterMode::All | WatchFilterMode::FailedOnly => WatchFilterMode::Impacted,
                        };
                        eprintln!("\n[playright watch] Mode switched to: {}", mode.label());
                        if active_run.is_none() {
                            print_watch_controls_hint(is_tty, mode);
                        }
                    }
                    WatchKeyCmd::RunAll => {
                        accumulated_delta = FileDelta::default();
                        debounce_deadline = None;
                        if let Some(mut run) = active_run.take() {
                            eprintln!(
                                "\n[playright watch] Cancelling in-flight run (pid {})…",
                                run.pid_display()
                            );
                            run.cancel_and_reap().await;
                        }
                        eprintln!("\n[playright watch] Running all specs…");
                        last_active_targets = base_opts.targets.clone();
                        match ActiveChildRun::spawn(&exe_path, &cwd, paths, &base_opts) {
                            Ok(run) => active_run = Some(run),
                            Err(err) => {
                                eprintln!("[playright watch] Error: {err:#}");
                                print_watch_controls_hint(is_tty, mode);
                            }
                        }
                    }
                    WatchKeyCmd::RunFailed => {
                        accumulated_delta = FileDelta::default();
                        debounce_deadline = None;
                        let failed_cnt = count_last_failed(&results_dir);
                        if failed_cnt == 0 {
                            eprintln!("\n[playright watch] No failed tests recorded in last run (press 'a' to run all).");
                            if active_run.is_none() {
                                print_watch_controls_hint(is_tty, mode);
                            }
                        } else {
                            if let Some(mut run) = active_run.take() {
                                eprintln!(
                                    "\n[playright watch] Cancelling in-flight run (pid {})…",
                                    run.pid_display()
                                );
                                run.cancel_and_reap().await;
                            }
                            eprintln!("\n[playright watch] Re-running {failed_cnt} failed test(s) (--last-failed)…");
                            let mut run_opts = base_opts.clone();
                            run_opts.last_failed = true;
                            match ActiveChildRun::spawn(&exe_path, &cwd, paths, &run_opts) {
                                Ok(run) => active_run = Some(run),
                                Err(err) => {
                                    eprintln!("[playright watch] Error: {err:#}");
                                    print_watch_controls_hint(is_tty, mode);
                                }
                            }
                        }
                    }
                    WatchKeyCmd::UpdateSnapshots => {
                        accumulated_delta = FileDelta::default();
                        debounce_deadline = None;
                        if let Some(mut run) = active_run.take() {
                            eprintln!(
                                "\n[playright watch] Cancelling in-flight run (pid {})…",
                                run.pid_display()
                            );
                            run.cancel_and_reap().await;
                        }
                        let mut run_opts = base_opts.clone();
                        run_opts.update_snapshots = true;
                        run_opts.targets = last_active_targets.clone();
                        eprintln!("\n[playright watch] Updating snapshots (--update-snapshots)…");
                        match ActiveChildRun::spawn(&exe_path, &cwd, paths, &run_opts) {
                            Ok(run) => active_run = Some(run),
                            Err(err) => {
                                eprintln!("[playright watch] Error: {err:#}");
                                print_watch_controls_hint(is_tty, mode);
                            }
                        }
                    }
                }
            }
            _ = async {
                match active_run.as_mut() {
                    Some(run) => {
                        let _ = run.wait().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {
                if let Some(mut finished) = active_run.take() {
                    finished.drain_pumps().await;
                }
                if debounce_deadline.is_none() {
                    print_watch_controls_hint(is_tty, mode);
                }
            }
            _ = async {
                match debounce_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                debounce_deadline = None;
                let delta = std::mem::take(&mut accumulated_delta);
                if delta.is_empty() {
                    continue;
                }

                let candidates = candidate_specs_from_snapshot(&cwd, &prev, &base_opts.targets);
                let last_failed_count = count_last_failed(&results_dir);
                let plan = plan_watch_run(
                    &cwd,
                    &repo_root,
                    &base_opts.targets,
                    mode,
                    &delta,
                    &candidates,
                    impact_loader.get(),
                    &mut import_cache,
                    last_failed_count,
                );

                match plan {
                    WatchRunPlan::Skip { banner } => {
                        eprintln!("\n{banner}");
                        if active_run.is_none() {
                            print_watch_controls_hint(is_tty, mode);
                        }
                    }
                    WatchRunPlan::RunSpecs { targets, banner } => {
                        eprintln!("\n{banner}");
                        let mut run_opts = base_opts.clone();
                        run_opts.targets = targets.clone();
                        last_active_targets = targets;
                        match ActiveChildRun::spawn(&exe_path, &cwd, paths, &run_opts) {
                            Ok(run) => active_run = Some(run),
                            Err(err) => {
                                eprintln!("[playright watch] Error: {err:#}");
                                print_watch_controls_hint(is_tty, mode);
                            }
                        }
                    }
                    WatchRunPlan::RunLastFailed { banner } => {
                        eprintln!("\n{banner}");
                        let mut run_opts = base_opts.clone();
                        run_opts.last_failed = true;
                        match ActiveChildRun::spawn(&exe_path, &cwd, paths, &run_opts) {
                            Ok(run) => active_run = Some(run),
                            Err(err) => {
                                eprintln!("[playright watch] Error: {err:#}");
                                print_watch_controls_hint(is_tty, mode);
                            }
                        }
                    }
                    WatchRunPlan::RunAll { banner } => {
                        eprintln!("\n{banner}");
                        last_active_targets = base_opts.targets.clone();
                        match ActiveChildRun::spawn(&exe_path, &cwd, paths, &base_opts) {
                            Ok(run) => active_run = Some(run),
                            Err(err) => {
                                eprintln!("[playright watch] Error: {err:#}");
                                print_watch_controls_hint(is_tty, mode);
                            }
                        }
                    }
                }
            }
            _ = poll_interval.tick() => {
                let curr = snapshot_mtimes_async(cwd.clone(), extra_skip.clone()).await;
                let step_delta = detect_file_delta(&prev, &curr);
                if !step_delta.is_empty() {
                    prev = curr;
                    accumulated_delta.merge_from(step_delta);
                    debounce_deadline = Some(
                        tokio::time::Instant::now() + Duration::from_millis(DEBOUNCE_MS),
                    );
                    if let Some(mut run) = active_run.take() {
                        eprintln!(
                            "\n[playright watch] Save detected mid-run — cancelling obsolete run (pid {})…",
                            run.pid_display()
                        );
                        run.cancel_and_reap().await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::impact::SpecImpactEntry;

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "playright-watch-unit-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn detects_js_ts_spec_files_only_and_tracks_modifications_and_deletions() {
        assert!(is_spec_file(Path::new("tests/login.spec.ts")));
        assert!(is_spec_file(Path::new("tests/login.test.mjs")));
        assert!(is_spec_file(Path::new("tests/login.spec.mts")));
        assert!(!is_spec_file(Path::new("src/App.tsx")));
        assert!(!is_spec_file(Path::new("styles/app.test.css")));
        assert!(!is_spec_file(Path::new("fixtures/page.spec.html")));

        let t1 = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
        let t2 = SystemTime::UNIX_EPOCH + Duration::from_secs(20);
        let mut prev = HashMap::new();
        prev.insert(PathBuf::from("a.spec.ts"), t1);
        prev.insert(PathBuf::from("deleted.ts"), t1);
        let mut curr = HashMap::new();
        curr.insert(PathBuf::from("a.spec.ts"), t2);
        curr.insert(PathBuf::from("b.spec.ts"), t2);

        let delta = detect_file_delta(&prev, &curr);
        assert_eq!(
            delta.modified_or_added,
            vec![PathBuf::from("a.spec.ts"), PathBuf::from("b.spec.ts")]
        );
        assert_eq!(delta.deleted, vec![PathBuf::from("deleted.ts")]);
    }

    #[test]
    fn snapshot_mtimes_strictly_ignores_artifact_report_snapshot_and_heal_outputs() {
        let root = make_temp_dir("ignore-artifacts");
        fs::create_dir_all(root.join("tests/checkout.spec.ts-snapshots")).unwrap();
        fs::create_dir_all(root.join("test-results")).unwrap();
        fs::create_dir_all(root.join("playwright-report")).unwrap();
        fs::create_dir_all(root.join("blob-report")).unwrap();
        fs::create_dir_all(root.join(".playright/mocks")).unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(root.join("custom-out")).unwrap();

        let watched_spec = root.join("tests/checkout.spec.ts");
        fs::write(&watched_spec, "test('ok', () => {});\n").unwrap();

        // Write every kind of runner/heal/audit/snapshot artifact that could cause a loop:
        fs::write(root.join("test-results/results.json"), "{}").unwrap();
        fs::write(root.join("test-results/.playright-heal.json"), "{}").unwrap();
        fs::write(root.join("test-results/.last-run.json"), "{}").unwrap();
        fs::write(root.join("playwright-report/index.html"), "<html></html>").unwrap();
        fs::write(root.join("blob-report/report.json"), "{}").unwrap();
        fs::write(root.join(".playright/impact-map.json"), "{}").unwrap();
        fs::write(root.join(".playright/history.jsonl"), "{}\n").unwrap();
        fs::write(root.join(".playright-heal.json"), "{}").unwrap();
        fs::write(root.join("playright-audit.json"), "{}").unwrap();
        fs::write(
            root.join("tests/checkout.spec.ts-snapshots/snap.json"),
            "{}",
        )
        .unwrap();
        fs::write(root.join("node_modules/pkg/index.js"), "export {}").unwrap();
        fs::write(root.join("custom-out/results.json"), "{}").unwrap();

        let mut extra = HashSet::new();
        insert_skip_path_variants(&mut extra, &root, Path::new("custom-out"));
        // Also register a `./`-prefixed output dir BEFORE it exists on disk (as happens on
        // watch startup when `--output ./lazy-out` hasn't been created by the first run yet).
        insert_skip_path_variants(&mut extra, &root, Path::new("./lazy-out"));
        fs::create_dir_all(root.join("lazy-out")).unwrap();
        fs::write(root.join("lazy-out/results.json"), "{}").unwrap();

        let snap = snapshot_mtimes(&root, &extra);
        assert_eq!(snap.len(), 1, "unexpected watched files: {snap:?}");
        assert!(snap.contains_key(&watched_spec));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_watch_run_selects_spec_helper_route_and_falls_back_safely() {
        let root = make_temp_dir("planner");
        fs::create_dir_all(root.join("tests/helpers")).unwrap();
        fs::create_dir_all(root.join("src/components")).unwrap();

        let spec_checkout = root.join("tests/checkout.spec.ts");
        let spec_login = root.join("tests/login.spec.ts");
        let helper_auth = root.join("tests/helpers/auth.ts");
        let comp_checkout = root.join("src/components/Checkout.tsx");
        let unmapped_css = root.join("src/theme.css");

        fs::write(
            &spec_checkout,
            "import { test } from '@crewkit/playright';\ntest('c', () => {});\n",
        )
        .unwrap();
        fs::write(
            &spec_login,
            "import { login } from './helpers/auth';\ntest('l', () => {});\n",
        )
        .unwrap();
        fs::write(&helper_auth, "export function login() {}\n").unwrap();
        fs::write(&comp_checkout, "export function Checkout() {}\n").unwrap();
        fs::write(&unmapped_css, "body { color: #111; }\n").unwrap();

        let candidates = vec![spec_checkout.clone(), spec_login.clone()];
        let mut cache = ImportGraphCache::new();

        // 1. Direct spec edit -> selects only that spec
        let plan_spec = plan_watch_run(
            &root,
            &root,
            &[],
            WatchFilterMode::Impacted,
            &FileDelta {
                modified_or_added: vec![spec_checkout.clone()],
                deleted: vec![],
            },
            &candidates,
            &ImpactMap::default(),
            &mut cache,
            0,
        );
        assert_eq!(
            plan_spec,
            WatchRunPlan::RunSpecs {
                targets: vec!["tests/checkout.spec.ts".to_string()],
                banner: match &plan_spec {
                    WatchRunPlan::RunSpecs { banner, .. } => banner.clone(),
                    _ => String::new(),
                },
            }
        );

        // 2. Imported helper edit -> selects dependent spec even on cold impact map
        let plan_helper = plan_watch_run(
            &root,
            &root,
            &[],
            WatchFilterMode::Impacted,
            &FileDelta {
                modified_or_added: vec![helper_auth],
                deleted: vec![],
            },
            &candidates,
            &ImpactMap::default(),
            &mut cache,
            0,
        );
        match plan_helper {
            WatchRunPlan::RunSpecs { targets, banner } => {
                assert_eq!(targets, vec!["tests/login.spec.ts".to_string()]);
                assert!(banner.contains("helpers/auth.ts"), "banner={banner}");
            }
            other => panic!("expected RunSpecs for helper edit, got {other:?}"),
        }

        // 3. Cold impact cache + unimported app component edit -> safe full-suite fallback
        let plan_cold = plan_watch_run(
            &root,
            &root,
            &[],
            WatchFilterMode::Impacted,
            &FileDelta {
                modified_or_added: vec![comp_checkout.clone()],
                deleted: vec![],
            },
            &candidates,
            &ImpactMap::default(),
            &mut cache,
            0,
        );
        match plan_cold {
            WatchRunPlan::RunAll { banner } => {
                assert!(banner.contains("cold impact cache"), "banner={banner}");
            }
            other => panic!("expected RunAll cold fallback, got {other:?}"),
        }

        // 4. Warm impact cache (`visitedRoutes` includes `/checkout`) -> selects only checkout spec!
        let mut warm_map = ImpactMap::default();
        warm_map.specs.insert(
            "tests/checkout.spec.ts".to_string(),
            SpecImpactEntry {
                routes: vec!["/checkout".to_string()],
                imports: vec![],
                updated_at: String::new(),
            },
        );
        warm_map.specs.insert(
            "tests/login.spec.ts".to_string(),
            SpecImpactEntry {
                routes: vec!["/login".to_string()],
                imports: vec![],
                updated_at: String::new(),
            },
        );

        let plan_route = plan_watch_run(
            &root,
            &root,
            &[],
            WatchFilterMode::Impacted,
            &FileDelta {
                modified_or_added: vec![comp_checkout],
                deleted: vec![],
            },
            &candidates,
            &warm_map,
            &mut cache,
            0,
        );
        match plan_route {
            WatchRunPlan::RunSpecs { targets, banner } => {
                assert_eq!(targets, vec!["tests/checkout.spec.ts".to_string()]);
                assert!(banner.contains("/checkout"), "banner={banner}");
            }
            other => panic!("expected RunSpecs for route match, got {other:?}"),
        }

        // 5. Warm impact cache + unmapped CSS edit when last run had failures -> re-runs last-failed!
        let plan_unmapped_failed = plan_watch_run(
            &root,
            &root,
            &[],
            WatchFilterMode::Impacted,
            &FileDelta {
                modified_or_added: vec![unmapped_css.clone()],
                deleted: vec![],
            },
            &candidates,
            &warm_map,
            &mut cache,
            2,
        );
        assert!(matches!(
            plan_unmapped_failed,
            WatchRunPlan::RunLastFailed { .. }
        ));

        // 6. Warm impact cache + unmapped CSS edit when last run was green -> full suite fallback!
        let plan_unmapped_green = plan_watch_run(
            &root,
            &root,
            &[],
            WatchFilterMode::Impacted,
            &FileDelta {
                modified_or_added: vec![unmapped_css],
                deleted: vec![],
            },
            &candidates,
            &warm_map,
            &mut cache,
            0,
        );
        assert!(matches!(plan_unmapped_green, WatchRunPlan::RunAll { .. }));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_watch_keys_and_merge_rapid_file_deltas() {
        assert_eq!(parse_watch_key_byte(b'a', false), Some(WatchKeyCmd::RunAll));
        assert_eq!(
            parse_watch_key_byte(b'i', true),
            Some(WatchKeyCmd::ToggleImpacted)
        );
        assert_eq!(
            parse_watch_key_byte(b'f', true),
            Some(WatchKeyCmd::RunFailed)
        );
        assert_eq!(
            parse_watch_key_byte(b'u', true),
            Some(WatchKeyCmd::UpdateSnapshots)
        );
        assert_eq!(parse_watch_key_byte(b'q', true), Some(WatchKeyCmd::Quit));
        assert_eq!(parse_watch_key_byte(0x03, true), Some(WatchKeyCmd::Quit));
        assert_eq!(parse_watch_key_byte(0x03, false), None);

        let mut acc = FileDelta {
            modified_or_added: vec![PathBuf::from("a.ts"), PathBuf::from("temp.ts")],
            deleted: vec![],
        };
        acc.merge_from(FileDelta {
            modified_or_added: vec![PathBuf::from("b.ts")],
            deleted: vec![PathBuf::from("temp.ts")],
        });
        assert_eq!(
            acc.modified_or_added,
            vec![PathBuf::from("a.ts"), PathBuf::from("b.ts")]
        );
        assert_eq!(acc.deleted, vec![PathBuf::from("temp.ts")]);
    }

    #[cfg(unix)]
    #[test]
    fn terminal_mode_guard_restores_termios_on_drop_and_unwind() {
        unsafe {
            let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            if master < 0 {
                return;
            }
            if libc::grantpt(master) != 0 || libc::unlockpt(master) != 0 {
                libc::close(master);
                return;
            }
            let name_ptr = libc::ptsname(master);
            if name_ptr.is_null() {
                libc::close(master);
                return;
            }
            let slave = libc::open(name_ptr, libc::O_RDWR | libc::O_NOCTTY);
            if slave < 0 {
                libc::close(master);
                return;
            }

            let mut before: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(slave, &mut before), 0);
            assert_ne!(before.c_lflag & libc::ICANON, 0);
            assert_ne!(before.c_lflag & libc::ECHO, 0);

            // Verify cbreak disables ICANON & ECHO while guard is alive, and restores on panic unwind!
            let unwind_res = std::panic::catch_unwind(|| {
                let _guard =
                    TerminalModeGuard::enter_cbreak_if_tty(slave).expect("slave is a TTY");
                let mut during: libc::termios = std::mem::zeroed();
                assert_eq!(libc::tcgetattr(slave, &mut during), 0);
                assert_eq!(during.c_lflag & libc::ICANON, 0);
                assert_eq!(during.c_lflag & libc::ECHO, 0);
                assert_ne!(during.c_lflag & libc::ISIG, 0);
                panic!("simulated panic while in cbreak mode");
            });
            assert!(unwind_res.is_err());

            let mut after: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(slave, &mut after), 0);
            let mask = libc::ICANON | libc::ECHO | libc::ISIG;
            assert_eq!(
                after.c_lflag & mask,
                before.c_lflag & mask,
                "termios ICANON|ECHO|ISIG flags must be restored"
            );

            libc::close(slave);
            libc::close(master);
        }
    }

    #[tokio::test]
    async fn terminate_and_reap_child_kills_exact_pid_and_leaves_no_zombie() {
        let mut child = TokioCommand::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id().expect("child has pid");
        terminate_and_reap_child(&mut child, 100).await;
        // Once reaped by tokio, `child.id()` becomes None and `kill(pid, 0)` fails with ESRCH.
        assert!(child.id().is_none(), "child must be reaped");
        #[cfg(unix)]
        unsafe {
            let rc = libc::kill(pid as libc::pid_t, 0);
            assert_eq!(rc, -1, "process {pid} must no longer exist");
        }
    }
}
