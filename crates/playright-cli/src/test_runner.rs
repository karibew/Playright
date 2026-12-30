use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context;

use playright_daemon::config::{PlayRightConfig, RuntimePaths};
use playright_daemon::retention::{self, Kind};
use playright_daemon::web_server::{self, Address, Reply, Request};
use playright_protocol::framing::{read_frame, write_frame, WireFormat::MsgPack};
use tokio::net::UnixStream;
use playright_protocol::{Command, DaemonLaunchInfo, EngineKind, ResponsePayload};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command as TokioCommand;

use crate::client::{connect, send_command, send_command_no_retry};

#[derive(Debug, Clone)]
pub struct TestCmdOpts {
    pub targets: Vec<String>,
    pub config: Option<String>,
    pub workers: Option<usize>,
    pub grep: Option<String>,
    pub project: Option<String>,
    pub reporter: Option<String>,
    /// `--json`: the JSON report goes to stdout, replacing every other reporter.
    pub json: bool,
    pub update_snapshots: bool,
    pub retries: Option<usize>,
    /// `--repeat-each`: runs each test of the projects the run is about this many times.
    pub repeat_each: Option<usize>,
    pub forbid_only: bool,
    pub engine_override: Option<EngineKind>,
    /// `--timeout`: per-test timeout in ms (overrides `timeout` in config).
    pub timeout_ms: Option<u64>,
    /// `--output`: folder for output artifacts (overrides `outputDir` in config).
    pub output_dir: Option<String>,
    pub max_failures: Option<usize>,
    pub global_timeout: Option<u64>,
    pub grep_invert: Option<String>,
    pub list: bool,
    pub pass_with_no_tests: bool,
    pub fail_on_flaky_tests: bool,
    pub last_failed: bool,
    pub only_changed: Option<String>,
    pub shard: Option<String>,
    /// `--debug`: forces 1 worker, disables timeouts, sets headed mode + `PWDEBUG=1`.
    pub debug: bool,
    /// `--audit`: comma-separated quality gates (`a11y`, `perf`, `security`, or `all`).
    pub audit: Option<String>,
    /// `--quarantine`: downgrade failures of tests listed in `.playright/quarantine.json` to warnings.
    pub quarantine: bool,
    /// Suppress interactive HTML report auto-open (used by `playright test --watch`).
    pub suppress_html_open: bool,
    /// `--impacted`: smart test selection from git diff + transitive imports + `.playright/impact-map.json`.
    pub impacted: bool,
    /// `--base`: explicit git base ref for `--impacted`.
    pub impact_base: Option<String>,
    /// `--impact-map`: override path to `.playright/impact-map.json`.
    pub impact_map: Option<PathBuf>,
    /// `--mock`: deterministic network mock vault mode (`record`, `replay`, `auto`, `off`).
    pub mock_mode: Option<String>,
    /// `--mock-dir`: override directory for `.mock.json` vaults.
    pub mock_dir: Option<PathBuf>,
    /// `--matrix`: cross-viewport × theme × engine matrix spec (e.g. `desktop,mobile x light,dark x chromium,webkit`).
    pub matrix: Option<String>,
}

/// Validate the comma-separated `--audit` CLI flag early so typos fail fast before spawning workers.
pub fn validate_audit_flag(raw: &str) -> anyhow::Result<()> {
    let mut saw_any = false;
    for tok in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        saw_any = true;
        match tok.to_ascii_lowercase().as_str() {
            "all" | "a11y" | "accessibility" | "perf" | "performance" | "security" | "sec" => {}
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
    Ok(())
}

/// Safety cap on total expanded matrix cells to prevent accidental process storms.
const MAX_MATRIX_CELLS: usize = 64;

/// Metadata for a single cell in a `--matrix` test run (LOT-02).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MatrixCellMeta {
    /// Canonical cell identifier, e.g. `"desktop-light-chromium"` or `"1440x900-dark-webkit"`.
    pub(crate) id: String,
    /// Viewport preset or `"<W>x<H>"` label, e.g. `"desktop"`, `"tablet"`, `"mobile"`, `"1440x900"`.
    pub(crate) viewport: String,
    /// Viewport width in CSS pixels.
    pub(crate) width: u32,
    /// Viewport height in CSS pixels.
    pub(crate) height: u32,
    /// Color scheme (`"light"`, `"dark"`, or `"no-preference"`).
    pub(crate) theme: String,
    /// Browser engine (`"chromium"`, `"webkit"`, or `"ios-safari"`).
    pub(crate) engine: String,
    /// Whether mobile emulation is enabled for this cell.
    pub(crate) is_mobile: bool,
    /// Whether touch emulation is enabled for this cell.
    pub(crate) has_touch: bool,
    /// Device scale factor (e.g. 1, 2, 3).
    pub(crate) device_scale_factor: u32,
    /// Original config project name if expanded from a configured project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) base_project: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MatrixViewport {
    label: String,
    width: u32,
    height: u32,
    is_mobile: bool,
    has_touch: bool,
    device_scale_factor: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedMatrixSpec {
    pub(crate) cells: Vec<MatrixCellMeta>,
    pub(crate) warnings: Vec<String>,
}

fn engine_kind_str(e: EngineKind) -> &'static str {
    match e {
        EngineKind::Chromium => "chromium",
        EngineKind::WebKit => "webkit",
        EngineKind::IosSafari => "ios-safari",
    }
}

fn engine_kind_from_str(s: &str) -> EngineKind {
    match s {
        "webkit" => EngineKind::WebKit,
        "ios-safari" | "ios" => EngineKind::IosSafari,
        _ => EngineKind::Chromium,
    }
}

fn sanitize_matrix_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "cell".to_string()
    } else {
        trimmed.to_string()
    }
}

fn desktop_viewport() -> MatrixViewport {
    MatrixViewport {
        label: "desktop".to_string(),
        width: 1280,
        height: 720,
        is_mobile: false,
        has_touch: false,
        device_scale_factor: 1,
    }
}

fn tablet_viewport() -> MatrixViewport {
    MatrixViewport {
        label: "tablet".to_string(),
        width: 768,
        height: 1024,
        is_mobile: true,
        has_touch: true,
        device_scale_factor: 2,
    }
}

fn mobile_viewport() -> MatrixViewport {
    MatrixViewport {
        label: "mobile".to_string(),
        width: 390,
        height: 844,
        is_mobile: true,
        has_touch: true,
        device_scale_factor: 3,
    }
}

fn parse_matrix_viewport(tok: &str) -> Option<MatrixViewport> {
    let lower = tok.trim().to_ascii_lowercase();
    match lower.as_str() {
        "desktop" => return Some(desktop_viewport()),
        "tablet" => return Some(tablet_viewport()),
        "mobile" => return Some(mobile_viewport()),
        _ => {}
    }
    let (w_str, h_str) = lower.split_once('x')?;
    if w_str.is_empty()
        || h_str.is_empty()
        || !w_str.bytes().all(|b| b.is_ascii_digit())
        || !h_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let width: u32 = w_str.parse().ok()?;
    let height: u32 = h_str.parse().ok()?;
    if !(100..=7680).contains(&width) || !(100..=4320).contains(&height) {
        return None;
    }
    let is_mobile = width <= 500;
    Some(MatrixViewport {
        label: format!("{width}x{height}"),
        width,
        height,
        is_mobile,
        has_touch: is_mobile,
        device_scale_factor: if is_mobile { 2 } else { 1 },
    })
}

fn parse_matrix_theme(tok: &str) -> Option<&'static str> {
    match tok.trim().to_ascii_lowercase().as_str() {
        "light" => Some("light"),
        "dark" => Some("dark"),
        "no-preference" | "nopreference" => Some("no-preference"),
        _ => None,
    }
}

fn parse_matrix_engine(tok: &str) -> Option<EngineKind> {
    match tok.trim().to_ascii_lowercase().as_str() {
        "chromium" | "chrome" => Some(EngineKind::Chromium),
        "webkit" | "safari" => Some(EngineKind::WebKit),
        "ios-safari" | "ios" => Some(EngineKind::IosSafari),
        _ => None,
    }
}

fn split_matrix_groups(raw: &str) -> Vec<String> {
    let mut groups: Vec<String> = Vec::new();
    for segment in raw.split([';', '×']) {
        let mut current = String::new();
        for word in segment.split_whitespace() {
            if word.eq_ignore_ascii_case("x") {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    groups.push(trimmed.to_string());
                }
                current.clear();
                continue;
            }
            if word.contains('=') && !current.trim().is_empty() {
                groups.push(current.trim().to_string());
                current.clear();
            }
            if !current.is_empty() {
                current.push(' ');
            }
            current.push_str(word);
        }
        let trimmed = current.trim();
        if !trimmed.is_empty() {
            groups.push(trimmed.to_string());
        }
    }
    groups
}

fn push_unique<T: PartialEq>(vec: &mut Vec<T>, item: T) {
    if !vec.contains(&item) {
        vec.push(item);
    }
}

/// Validate the `--matrix[=<spec>]` CLI flag early so typos fail fast before spawning workers.
pub fn validate_matrix_flag(
    raw: &str,
    engine_override: Option<EngineKind>,
) -> anyhow::Result<()> {
    parse_matrix_spec(
        raw,
        engine_override,
        cfg!(any(target_os = "macos", target_os = "linux")),
        cfg!(target_os = "macos"),
    )
    .map(|_| ())
}

/// Parse and expand a `--matrix` specification into concrete matrix cells.
pub(crate) fn parse_matrix_spec(
    raw: &str,
    engine_override: Option<EngineKind>,
    webkit_supported: bool,
    ios_supported: bool,
) -> anyhow::Result<ParsedMatrixSpec> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!(
            "empty --matrix specification; omit the value for the default matrix or pass e.g. --matrix=\"desktop,mobile x light,dark x chromium,webkit\""
        );
    }

    let mut viewports: Vec<MatrixViewport> = Vec::new();
    let mut themes: Vec<String> = Vec::new();
    let mut engines: Vec<EngineKind> = Vec::new();
    let mut explicit_engines = false;

    if trimmed.eq_ignore_ascii_case("default") {
        viewports.push(desktop_viewport());
        viewports.push(mobile_viewport());
        themes.push("light".to_string());
        themes.push("dark".to_string());
        if let Some(ov) = engine_override {
            engines.push(ov);
        } else {
            engines.push(EngineKind::Chromium);
            engines.push(EngineKind::WebKit);
        }
    } else {
        let groups = split_matrix_groups(trimmed);
        if groups.is_empty() {
            anyhow::bail!("empty --matrix specification");
        }
        for group in groups {
            if let Some((raw_key, raw_vals)) = group.split_once('=') {
                let key = raw_key.trim().to_ascii_lowercase();
                let vals: Vec<&str> = raw_vals
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                if vals.is_empty() {
                    anyhow::bail!("empty value list for --matrix dimension `{key}`");
                }
                match key.as_str() {
                    "viewport" | "viewports" | "vp" => {
                        for tok in vals {
                            let vp = parse_matrix_viewport(tok).ok_or_else(|| {
                                anyhow::anyhow!(
                                    "Invalid --matrix viewport `{tok}`. Valid: desktop, tablet, mobile, or <W>x<H> (100..=7680 x 100..=4320)"
                                )
                            })?;
                            push_unique(&mut viewports, vp);
                        }
                    }
                    "theme" | "themes" | "colorscheme" | "color-scheme" | "color_scheme" => {
                        for tok in vals {
                            let theme = parse_matrix_theme(tok).ok_or_else(|| {
                                anyhow::anyhow!(
                                    "Invalid --matrix theme `{tok}`. Valid: light, dark, no-preference"
                                )
                            })?;
                            push_unique(&mut themes, theme.to_string());
                        }
                    }
                    "engine" | "engines" | "browser" | "browsers" => {
                        explicit_engines = true;
                        for tok in vals {
                            let eng = parse_matrix_engine(tok).ok_or_else(|| {
                                anyhow::anyhow!(
                                    "Invalid --matrix engine `{tok}`. Valid: chromium, webkit, ios-safari"
                                )
                            })?;
                            push_unique(&mut engines, eng);
                        }
                    }
                    other => {
                        anyhow::bail!(
                            "Unknown --matrix dimension `{other}`. Valid dimensions: viewport, theme, engine"
                        );
                    }
                }
            } else {
                let vals: Vec<&str> = group
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                if vals.is_empty() {
                    continue;
                }
                let mut group_dim: Option<&'static str> = None;
                for tok in vals {
                    if let Some(vp) = parse_matrix_viewport(tok) {
                        if group_dim.replace("viewport").is_some_and(|prev| prev != "viewport") {
                            anyhow::bail!(
                                "Mixed dimensions in --matrix group `{group}`; separate dimensions with ` x ` or `;`"
                            );
                        }
                        push_unique(&mut viewports, vp);
                    } else if let Some(theme) = parse_matrix_theme(tok) {
                        if group_dim.replace("theme").is_some_and(|prev| prev != "theme") {
                            anyhow::bail!(
                                "Mixed dimensions in --matrix group `{group}`; separate dimensions with ` x ` or `;`"
                            );
                        }
                        push_unique(&mut themes, theme.to_string());
                    } else if let Some(eng) = parse_matrix_engine(tok) {
                        if group_dim.replace("engine").is_some_and(|prev| prev != "engine") {
                            anyhow::bail!(
                                "Mixed dimensions in --matrix group `{group}`; separate dimensions with ` x ` or `;`"
                            );
                        }
                        explicit_engines = true;
                        push_unique(&mut engines, eng);
                    } else {
                        anyhow::bail!(
                            "Unknown --matrix value `{tok}`. Valid viewports: desktop, tablet, mobile, <W>x<H>; themes: light, dark, no-preference; engines: chromium, webkit, ios-safari"
                        );
                    }
                }
            }
        }

        if viewports.is_empty() {
            viewports.push(desktop_viewport());
        }
        if themes.is_empty() {
            themes.push("light".to_string());
        }
        if engines.is_empty() {
            engines.push(engine_override.unwrap_or(EngineKind::Chromium));
        } else if let Some(ov) = engine_override
            .filter(|&ov| explicit_engines && (engines.len() != 1 || engines[0] != ov))
        {
            anyhow::bail!(
                "--engine {} conflicts with explicit engine axis in --matrix; omit --engine or select a single matching engine",
                engine_kind_str(ov)
            );
        }
    }

    let mut warnings: Vec<String> = Vec::new();
    let mut runnable_engines: Vec<EngineKind> = Vec::new();
    for eng in engines {
        if !webkit_supported && eng == EngineKind::WebKit {
            warnings.push(format!(
                "[playright] matrix: skipping {} on {} (requires macOS or Linux)",
                engine_kind_str(eng),
                std::env::consts::OS
            ));
            continue;
        }
        if !ios_supported && eng == EngineKind::IosSafari {
            warnings.push(format!(
                "[playright] matrix: skipping {} on {} (requires macOS)",
                engine_kind_str(eng),
                std::env::consts::OS
            ));
            continue;
        }
        runnable_engines.push(eng);
    }
    if runnable_engines.is_empty() {
        anyhow::bail!(
            "--matrix produced 0 runnable cells on {} (webkit requires macOS or Linux; ios-safari requires macOS)",
            std::env::consts::OS
        );
    }

    let total = viewports
        .len()
        .saturating_mul(themes.len())
        .saturating_mul(runnable_engines.len());
    if total > MAX_MATRIX_CELLS {
        anyhow::bail!(
            "--matrix expanded to {total} cells, exceeding safety limit of {MAX_MATRIX_CELLS}; narrow one or more dimensions"
        );
    }

    let mut cells = Vec::with_capacity(total);
    for vp in &viewports {
        for theme in &themes {
            for &eng in &runnable_engines {
                let eng_str = engine_kind_str(eng).to_string();
                let id = sanitize_matrix_segment(&format!("{}-{}-{}", vp.label, theme, eng_str));
                cells.push(MatrixCellMeta {
                    id,
                    viewport: vp.label.clone(),
                    width: vp.width,
                    height: vp.height,
                    theme: theme.clone(),
                    engine: eng_str,
                    is_mobile: vp.is_mobile,
                    has_touch: vp.has_touch,
                    device_scale_factor: vp.device_scale_factor,
                    base_project: None,
                });
            }
        }
    }

    Ok(ParsedMatrixSpec { cells, warnings })
}

fn merge_matrix_use(base_use: Option<&serde_json::Value>, cell: &MatrixCellMeta) -> serde_json::Value {
    let mut map = match base_use {
        Some(serde_json::Value::Object(m)) => m.clone(),
        _ => serde_json::Map::new(),
    };
    map.insert(
        "viewport".to_string(),
        serde_json::json!({ "width": cell.width, "height": cell.height }),
    );
    map.insert(
        "colorScheme".to_string(),
        serde_json::Value::String(cell.theme.clone()),
    );
    map.insert(
        "engine".to_string(),
        serde_json::Value::String(cell.engine.clone()),
    );
    map.insert("isMobile".to_string(), serde_json::Value::Bool(cell.is_mobile));
    map.insert("hasTouch".to_string(), serde_json::Value::Bool(cell.has_touch));
    map.insert(
        "deviceScaleFactor".to_string(),
        serde_json::Value::Number(serde_json::Number::from(cell.device_scale_factor)),
    );
    serde_json::Value::Object(map)
}

fn expand_project_runs_for_matrix(
    runs: Vec<ProjectRun>,
    cells: &[MatrixCellMeta],
) -> (Vec<ProjectRun>, HashMap<String, MatrixCellMeta>) {
    let dep_targets: HashSet<String> = runs
        .iter()
        .flat_map(|r| r.dependencies.iter().cloned())
        .collect();
    let mut expanded = Vec::with_capacity(runs.len() * cells.len().max(1));
    let mut cell_map: HashMap<String, MatrixCellMeta> = HashMap::new();

    for run in runs {
        if run.is_teardown
            || run.teardown.as_deref().is_some_and(|t| !t.is_empty())
            || run.name.as_ref().is_some_and(|n| dep_targets.contains(n))
        {
            expanded.push(run);
            continue;
        }
        for cell in cells {
            let base_project = run.name.clone().filter(|n| !n.is_empty());
            let synth_name = match &base_project {
                Some(base) => format!("{}-{}", sanitize_matrix_segment(base), cell.id),
                None => cell.id.clone(),
            };
            let mut cell_meta = cell.clone();
            cell_meta.base_project = base_project;
            let merged_use = merge_matrix_use(run.r#use.as_ref(), &cell_meta);
            let eng_kind = engine_kind_from_str(&cell_meta.engine);
            cell_map.insert(synth_name.clone(), cell_meta.clone());
            expanded.push(ProjectRun {
                project_index: run.project_index,
                repeat_each: run.repeat_each,
                name: Some(synth_name),
                r#use: Some(merged_use),
                dependencies: run.dependencies.clone(),
                teardown: run.teardown.clone(),
                teardown_for: run.teardown_for.clone(),
                is_teardown: run.is_teardown,
                retries: run.retries,
                timeout: run.timeout,
                test_dir: run.test_dir.clone(),
                output_dir: run.output_dir.clone(),
                files: run.files.clone(),
                all_files: run.all_files.clone(),
                unfiltered: run.unfiltered,
                fully_parallel: run.fully_parallel,
                matrix_cell: Some(cell_meta),
                engine_override: Some(eng_kind),
            });
        }
    }

    (expanded, cell_map)
}

fn apply_debug_mode_overrides(opts: &mut TestCmdOpts, extra_env: &mut HashMap<String, String>) {
    if let Some(ref audit) = opts.audit {
        extra_env.insert("PLAYRIGHT_AUDIT".to_string(), audit.trim().to_string());
    }
    if let Some(ref mock_mode) = opts.mock_mode {
        extra_env.insert("PLAYRIGHT_MOCK".to_string(), mock_mode.trim().to_string());
    }
    if let Some(ref mock_dir) = opts.mock_dir {
        extra_env.insert(
            "PLAYRIGHT_MOCK_DIR".to_string(),
            mock_dir.to_string_lossy().to_string(),
        );
    }
    if !opts.debug {
        return;
    }
    opts.workers = Some(1);
    opts.timeout_ms = Some(0);
    opts.global_timeout = Some(0);
    extra_env.insert("PWDEBUG".to_string(), "1".to_string());
    extra_env.insert("PLAYRIGHT_HEADED".to_string(), "1".to_string());
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum LoadedWebServerField {
    Single(LoadedWebServerMeta),
    Multiple(Vec<LoadedWebServerMeta>),
}

/// Default threshold (5 minutes, matching Playwright) for `reportSlowTests`.
const DEFAULT_SLOW_TEST_THRESHOLD_MS: u64 = 300_000;
/// Default maximum number of slow tests reported (matching Playwright).
const DEFAULT_SLOW_TEST_MAX: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReportSlowTestsConfig {
    max: usize,
    threshold_ms: u64,
}

impl Default for ReportSlowTestsConfig {
    fn default() -> Self {
        Self {
            max: DEFAULT_SLOW_TEST_MAX,
            threshold_ms: DEFAULT_SLOW_TEST_THRESHOLD_MS,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawReportSlowTests {
    max: Option<usize>,
    threshold: Option<u64>,
}

/// Distinguishes omitted `reportSlowTests` (`None` -> default) from explicit `reportSlowTests: null`
/// (`Some(None)` -> disabled) and `reportSlowTests: { ... }` (`Some(Some(raw))`).
fn deserialize_report_slow_tests<'de, D>(
    deserializer: D,
) -> Result<Option<Option<RawReportSlowTests>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<RawReportSlowTests>::deserialize(deserializer)?))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[allow(dead_code)]
enum PreserveOutput {
    #[default]
    Always,
    Never,
    FailuresOnly,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CaptureGitInfoConfig {
    commit: Option<bool>,
    diff: Option<bool>,
}

/// Parses `workers` in `playwright.config.ts`: accepts `null`, a positive integer (`4`),
/// or a Playwright percentage string (`"50%"`, resolved against logical CPU count, clamped >= 1) (#201).
fn parse_workers_value(val: &serde_json::Value) -> Result<Option<usize>, String> {
    match val {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Number(n) => n
            .as_u64()
            .map(|v| Some(v as usize))
            .ok_or_else(|| format!("expected non-negative integer for workers, got {n}")),
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if let Some(pct_str) = trimmed.strip_suffix('%') {
                let pct: f64 = pct_str
                    .trim()
                    .parse()
                    .map_err(|_| format!("invalid workers percentage: {s:?}"))?;
                if !pct.is_finite() || pct <= 0.0 {
                    return Err(format!("workers percentage must be > 0, got {s:?}"));
                }
                let cpus = std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(2);
                let computed = ((cpus as f64) * (pct / 100.0)).floor().max(1.0) as usize;
                Ok(Some(computed))
            } else {
                let n: usize = trimmed
                    .parse()
                    .map_err(|_| format!("invalid workers string: {s:?}"))?;
                Ok(Some(n))
            }
        }
        other => Err(format!("invalid type for workers: expected number or percentage string, got {other}")),
    }
}

fn deserialize_workers<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    parse_workers_value(&val).map_err(serde::de::Error::custom)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
enum LoadedGlobalHook {
    Single(String),
    Multiple(Vec<String>),
}

impl LoadedGlobalHook {
    fn into_resolved(self, config_dir: &Path) -> anyhow::Result<Vec<String>> {
        let items = match self {
            LoadedGlobalHook::Single(s) => vec![s],
            LoadedGlobalHook::Multiple(v) => v,
        };
        let mut out = Vec::with_capacity(items.len());
        for raw in items {
            if raw.contains('\0') {
                anyhow::bail!("invalid global hook path: NUL byte is not allowed");
            }
            if raw.trim().is_empty() {
                continue;
            }
            let path = Path::new(&raw);
            let abs = if path.is_absolute() {
                path.to_path_buf()
            } else {
                config_dir.join(path)
            };
            out.push(abs.to_string_lossy().to_string());
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct LoadedConfigMeta {
    test_dir: Option<String>,
    #[serde(default, deserialize_with = "deserialize_workers")]
    workers: Option<usize>,
    #[serde(default)]
    fully_parallel: Option<bool>,
    retries: Option<usize>,
    repeat_each: Option<usize>,
    reporter: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "deserialize_report_slow_tests")]
    report_slow_tests: Option<Option<RawReportSlowTests>>,
    projects: Option<Vec<LoadedProjectMeta>>,
    web_server: Option<LoadedWebServerField>,
    global_setup: Option<LoadedGlobalHook>,
    global_teardown: Option<LoadedGlobalHook>,
    output_dir: Option<String>,
    #[allow(dead_code)]
    snapshot_dir: Option<String>,
    #[allow(dead_code)]
    snapshot_path_template: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    preserve_output: Option<PreserveOutput>,
    metadata: Option<serde_json::Map<String, serde_json::Value>>,
    capture_git_info: Option<CaptureGitInfoConfig>,
    tsconfig: Option<String>,
    max_failures: Option<usize>,
    global_timeout: Option<u64>,
    shard: Option<serde_json::Value>,
    /// Set by the loader when the config or a project declares `testMatch` / `testIgnore`.
    #[serde(rename = "__hasMatchers", default)]
    has_matchers: bool,
    /// Set by the loader when any project declares `grep` / `grepInvert`.
    #[serde(rename = "__hasProjectGrep", default)]
    has_project_grep: bool,
    #[serde(default)]
    r#use: Option<serde_json::Value>,
}

/// Launch-time-only Chromium options extracted from `use.channel` / `use.launchOptions`.
/// (`slowMo` is applied per-context in workers and intentionally excluded here.)
#[derive(Debug, Clone, Default)]
struct RequestedLaunchOptions {
    executable_path: Option<String>,
    channel: Option<String>,
    headless: Option<bool>,
    devtools: Option<bool>,
    args: Option<Vec<String>>,
    env: Option<serde_json::Map<String, serde_json::Value>>,
    timeout: Option<u64>,
    ignore_default_args: Option<serde_json::Value>,
    proxy_server: Option<String>,
    proxy_bypass: Option<String>,
}

impl RequestedLaunchOptions {
    fn merge_use_value(&mut self, use_val: &serde_json::Value) {
        if let Some(ch) = use_val.get("channel").and_then(|v| v.as_str()) {
            if !ch.is_empty() {
                self.channel = Some(ch.to_string());
            }
        }
        if let Some(h) = use_val.get("headless").and_then(|v| v.as_bool()) {
            self.headless = Some(h);
        }
        let Some(lo) = use_val.get("launchOptions").and_then(|v| v.as_object()) else {
            return;
        };
        if let Some(exe) = lo.get("executablePath").and_then(|v| v.as_str()) {
            if !exe.is_empty() {
                self.executable_path = Some(exe.to_string());
            }
        }
        if let Some(ch) = lo.get("channel").and_then(|v| v.as_str()) {
            if !ch.is_empty() {
                self.channel = Some(ch.to_string());
            }
        }
        if let Some(h) = lo.get("headless").and_then(|v| v.as_bool()) {
            self.headless = Some(h);
        }
        if let Some(dt) = lo.get("devtools").and_then(|v| v.as_bool()) {
            self.devtools = Some(dt);
        }
        if let Some(arr) = lo.get("args").and_then(|v| v.as_array()) {
            let parsed: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect();
            self.args = Some(parsed);
        }
        if let Some(env_obj) = lo.get("env").and_then(|v| v.as_object()) {
            if !env_obj.is_empty() {
                self.env = Some(env_obj.clone());
            }
        }
        if let Some(t) = lo.get("timeout").and_then(|v| v.as_u64()) {
            self.timeout = Some(t);
        }
        if let Some(ida) = lo.get("ignoreDefaultArgs") {
            if !ida.is_null() {
                self.ignore_default_args = Some(ida.clone());
            }
        }
        if let Some(proxy) = lo.get("proxy").and_then(|v| v.as_object()) {
            if let Some(s) = proxy.get("server").and_then(|v| v.as_str()) {
                if !s.is_empty() {
                    self.proxy_server = Some(s.to_string());
                }
            }
            if let Some(b) = proxy.get("bypass").and_then(|v| v.as_str()) {
                if !b.is_empty() {
                    self.proxy_bypass = Some(b.to_string());
                }
            }
        }
    }

    fn has_launch_time_options(&self) -> bool {
        self.executable_path.is_some()
            || self.channel.is_some()
            || self.headless.is_some()
            || self.devtools.is_some()
            || self.args.is_some()
            || self.env.is_some()
            || self.timeout.is_some()
            || self.ignore_default_args.is_some()
            || self.proxy_server.is_some()
            || self.proxy_bypass.is_some()
    }

    fn to_env_json(&self, resolved_channel_path: Option<&Path>) -> serde_json::Value {
        let mut obj = serde_json::Map::new();
        if let Some(ref exe) = self.executable_path {
            obj.insert("executablePath".to_string(), serde_json::Value::String(exe.clone()));
        } else if let Some(p) = resolved_channel_path {
            obj.insert(
                "executablePath".to_string(),
                serde_json::Value::String(p.to_string_lossy().to_string()),
            );
        }
        if let Some(ref ch) = self.channel {
            obj.insert("channel".to_string(), serde_json::Value::String(ch.clone()));
        }
        if let Some(h) = self.headless {
            obj.insert("headless".to_string(), serde_json::Value::Bool(h));
        }
        if let Some(dt) = self.devtools {
            obj.insert("devtools".to_string(), serde_json::Value::Bool(dt));
        }
        if let Some(ref args) = self.args {
            obj.insert(
                "args".to_string(),
                serde_json::Value::Array(
                    args.iter()
                        .map(|a| serde_json::Value::String(a.clone()))
                        .collect(),
                ),
            );
        }
        if let Some(ref env) = self.env {
            obj.insert("env".to_string(), serde_json::Value::Object(env.clone()));
        }
        if let Some(t) = self.timeout {
            obj.insert("timeout".to_string(), serde_json::json!(t));
        }
        if let Some(ref ida) = self.ignore_default_args {
            obj.insert("ignoreDefaultArgs".to_string(), ida.clone());
        }
        if self.proxy_server.is_some() || self.proxy_bypass.is_some() {
            let mut proxy = serde_json::Map::new();
            if let Some(ref s) = self.proxy_server {
                proxy.insert("server".to_string(), serde_json::Value::String(s.clone()));
            }
            if let Some(ref b) = self.proxy_bypass {
                proxy.insert("bypass".to_string(), serde_json::Value::String(b.clone()));
            }
            obj.insert("proxy".to_string(), serde_json::Value::Object(proxy));
        }
        serde_json::Value::Object(obj)
    }

    fn diff_against_running(&self, info: &DaemonLaunchInfo) -> Vec<&'static str> {
        let mut diffs = Vec::new();
        if let Some(ref ch) = self.channel {
            if info.channel.as_deref() != Some(ch.as_str()) {
                diffs.push("channel");
            }
        }
        if let Some(ref exe) = self.executable_path {
            if info.executable_path.as_deref() != Some(exe.as_str()) {
                diffs.push("executablePath");
            }
        }
        if let Some(h) = self.headless {
            if info.headless != h {
                diffs.push("headless");
            }
        }
        if let Some(dt) = self.devtools {
            if info.devtools != dt {
                diffs.push("devtools");
            }
        }
        if let Some(ref args) = self.args {
            if info.args != *args {
                diffs.push("args");
            }
        }
        if self.proxy_server.is_some() || self.proxy_bypass.is_some() {
            let server_diff = self.proxy_server.is_some()
                && info.proxy_server.as_deref() != self.proxy_server.as_deref();
            let bypass_diff = self.proxy_bypass.is_some()
                && info.proxy_bypass.as_deref() != self.proxy_bypass.as_deref();
            if server_diff || bypass_diff {
                diffs.push("proxy");
            }
        }
        if self.env.as_ref().is_some_and(|m| !m.is_empty()) && !info.has_custom_env {
            diffs.push("env");
        }
        let wants_ignore = matches!(
            self.ignore_default_args.as_ref(),
            Some(serde_json::Value::Bool(true)) | Some(serde_json::Value::Array(_))
        );
        if wants_ignore && !info.has_ignore_default_args {
            diffs.push("ignoreDefaultArgs");
        }
        diffs
    }
}

fn extract_requested_launch_options(
    cfg_meta: &LoadedConfigMeta,
    project_filter: Option<&str>,
) -> RequestedLaunchOptions {
    let mut out = RequestedLaunchOptions::default();
    if let Some(ref top_use) = cfg_meta.r#use {
        out.merge_use_value(top_use);
    }
    if let Some(ref projects) = cfg_meta.projects {
        if let Some(filter) = project_filter {
            if let Some(p) = projects.iter().find(|p| p.name == filter) {
                out.merge_use_value(&p.r#use);
            }
        } else if projects.len() == 1 {
            out.merge_use_value(&projects[0].r#use);
        } else {
            for p in projects {
                let mut proj_opts = RequestedLaunchOptions::default();
                proj_opts.merge_use_value(&p.r#use);
                if proj_opts.has_launch_time_options() {
                    out.merge_use_value(&p.r#use);
                    break;
                }
            }
        }
    }
    out
}

async fn ensure_daemon_with_launch_options(
    paths: &RuntimePaths,
    requested: &RequestedLaunchOptions,
) -> anyhow::Result<()> {
    if let Some(ref exe) = requested.executable_path {
        if !Path::new(exe).exists() {
            anyhow::bail!("launchOptions.executablePath does not exist: {exe}");
        }
    }
    let effective_headless = requested.headless.unwrap_or_else(|| {
        !requested.devtools.unwrap_or(false)
            && !matches!(
                std::env::var("PLAYRIGHT_HEADED").as_deref(),
                Ok("1") | Ok("true") | Ok("TRUE")
            )
    });
    let resolved_channel_path = if requested.executable_path.is_none() {
        if let Some(ref ch) = requested.channel {
            let resolved =
                playright_cdp::resolve_channel_binary(&paths.runtime_dir, ch, effective_headless)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            Some(resolved)
        } else {
            None
        }
    } else {
        None
    };

    if crate::client::is_remote_configured() {
        // Connect directly to remote daemon (verifying reachability & auth); never auto-spawn locally.
        let _ = connect(paths, false).await?;
        return Ok(());
    }

    let already_running = UnixStream::connect(&paths.socket_path).await.is_ok();
    let pre_pid = if already_running {
        std::fs::read_to_string(&paths.pid_path)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
    } else {
        None
    };
    // Always export launch-time env vars before `connect(paths, true)` so both cold starts AND
    // transparent auto-restarts of a stale idle daemon inherit the configured launch options.
    if requested.has_launch_time_options() {
        let json_val = requested.to_env_json(resolved_channel_path.as_deref());
        std::env::set_var("PLAYRIGHT_LAUNCH_OPTIONS_JSON", json_val.to_string());
        if let Some(ref ch) = requested.channel {
            std::env::set_var("PLAYRIGHT_CHROME_CHANNEL", ch);
        }
        if let Some(ref exe) = requested.executable_path {
            std::env::set_var("PLAYRIGHT_CHROME_PATH", exe);
        } else if let Some(ref resolved) = resolved_channel_path {
            std::env::set_var("PLAYRIGHT_CHROME_PATH", resolved);
        }
        if requested.headless == Some(false)
            || (requested.devtools == Some(true) && requested.headless.is_none())
        {
            std::env::set_var("PLAYRIGHT_HEADED", "1");
        }
    }

    let _ = connect(paths, true).await?;

    if already_running && requested.has_launch_time_options() {
        if let Ok(resp) = send_command_no_retry(paths, "default", Command::Status, false).await {
            if let Some(ResponsePayload::Status(st)) = resp.data {
                let daemon_was_reused = pre_pid.is_none_or(|old| old == st.daemon_pid);
                if daemon_was_reused {
                    let info = st.launch_info.unwrap_or(DaemonLaunchInfo {
                        headless: !st.headed,
                        ..DaemonLaunchInfo::default()
                    });
                    let diffs = requested.diff_against_running(&info);
                    if !diffs.is_empty() {
                        eprintln!(
                            "[playright] warning: shared playrightd is already running with different launch options ({}); restart with `playright daemon stop` to apply them (slowMo is still applied per-context)",
                            diffs.join(", ")
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

fn resolve_slow_tests_config(
    raw: Option<&Option<RawReportSlowTests>>,
) -> Option<ReportSlowTestsConfig> {
    match raw {
        None => Some(ReportSlowTestsConfig::default()),
        Some(None) => None,
        Some(Some(raw)) => Some(ReportSlowTestsConfig {
            max: raw.max.unwrap_or(DEFAULT_SLOW_TEST_MAX),
            threshold_ms: raw.threshold.unwrap_or(DEFAULT_SLOW_TEST_THRESHOLD_MS),
        }),
    }
}

impl LoadedConfigMeta {
    #[cfg(test)]
    fn slow_tests_config(&self) -> Option<ReportSlowTestsConfig> {
        resolve_slow_tests_config(self.report_slow_tests.as_ref())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LoadedProjectMeta {
    #[serde(default)]
    name: String,
    #[serde(default)]
    r#use: serde_json::Value,
    #[serde(default)]
    dependencies: Vec<String>,
    #[serde(default)]
    teardown: Option<String>,
    #[serde(default)]
    retries: Option<usize>,
    #[serde(default)]
    timeout: Option<u64>,
    #[serde(rename = "testDir", default)]
    test_dir: Option<String>,
    #[serde(rename = "outputDir", default)]
    output_dir: Option<String>,
    #[serde(rename = "repeatEach", default)]
    repeat_each: Option<usize>,
    #[serde(rename = "fullyParallel", default)]
    fully_parallel: Option<bool>,
}

struct ProjectRun {
    project_index: Option<usize>,
    repeat_each: Option<usize>,
    name: Option<String>,
    r#use: Option<serde_json::Value>,
    dependencies: Vec<String>,
    teardown: Option<String>,
    /// Setup project names whose `teardown` targets this project.
    teardown_for: Vec<String>,
    /// True when this project is referenced as another project's `teardown` (and not explicitly
    /// selected standalone via `--project=<this>`).
    is_teardown: bool,
    retries: Option<usize>,
    timeout: Option<u64>,
    test_dir: Option<PathBuf>,
    output_dir: Option<PathBuf>,
    files: Vec<String>,
    /// Every file the project matches, ignoring what the command line narrowed.
    all_files: Vec<String>,
    /// Runs as a dependency or teardown: file targets, line filters and `--grep` do not apply.
    unfiltered: bool,
    /// Run tests within a spec file concurrently across available workers.
    fully_parallel: bool,
    /// Matrix cell metadata when expanded via `--matrix` (LOT-02).
    matrix_cell: Option<MatrixCellMeta>,
    /// Per-project engine override (used by `--matrix` cells).
    engine_override: Option<EngineKind>,
}

/// Strips ANSI CSI/OSC escape sequences and control characters, truncating to 64 chars
/// for safe error display.
fn sanitize_engine_label(raw: &str) -> String {
    let mut out = String::new();
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.peek() == Some(&'\\')) {
                            if c == '\x1b' {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if ch.is_control() {
            continue;
        }
        out.push(ch);
        if out.chars().count() >= 64 {
            break;
        }
    }
    out
}

fn parse_config_engine_name(raw: &str, source_field: &str) -> anyhow::Result<EngineKind> {
    match raw {
        "chromium" => Ok(EngineKind::Chromium),
        "webkit" => Ok(EngineKind::WebKit),
        "ios-safari" | "ios" => Ok(EngineKind::IosSafari),
        other => {
            let safe = sanitize_engine_label(other);
            anyhow::bail!(
                "UnsupportedByEngine: PlayRight does not support browser engine \"{safe}\" (configured via {source_field}). Use \"chromium\" or \"webkit\", or pass `--browser chromium`."
            );
        }
    }
}

fn engine_kind_to_str(kind: EngineKind) -> &'static str {
    match kind {
        EngineKind::Chromium => "chromium",
        EngineKind::WebKit => "webkit",
        EngineKind::IosSafari => "ios-safari",
    }
}

/// Resolves and validates `use.engine` / `use.browserName` / `use.defaultBrowserType`
/// for a project (or top-level config when no projects are configured).
/// When `cli_override` is set, CLI `--engine`/`--browser` always takes precedence.
/// When `project_use` specifies `browserName` or `defaultBrowserType` without `engine`,
/// injects `"engine"` into `project_use` so it overrides top-level `config.use.engine`
/// while still allowing per-test `test.use({ engine })` overrides inside specs.
fn resolve_use_engine_config(
    top_use: Option<&serde_json::Value>,
    project_use: Option<&mut serde_json::Value>,
    cli_override: Option<EngineKind>,
    validate_unsupported: bool,
) -> anyhow::Result<Option<EngineKind>> {
    if let Some(ov) = cli_override {
        return Ok(Some(ov));
    }

    let proj_ref = project_use.as_deref();
    fn pick(val: Option<&serde_json::Value>) -> Option<(&str, &'static str)> {
        let obj = val?.as_object()?;
        if let Some(s) = obj.get("engine").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            return Some((s, "use.engine"));
        }
        if let Some(s) = obj.get("browserName").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            return Some((s, "use.browserName"));
        }
        if let Some(s) = obj
            .get("defaultBrowserType")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            return Some((s, "use.defaultBrowserType"));
        }
        None
    }

    let picked = pick(proj_ref).or_else(|| pick(top_use));
    let Some((raw, field)) = picked else {
        return Ok(None);
    };

    match parse_config_engine_name(raw, field) {
        Ok(kind) => {
            if let Some(serde_json::Value::Object(map)) = project_use {
                let has_explicit_engine = map
                    .get("engine")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.is_empty());
                let proj_picked = map
                    .get("browserName")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        map.get("defaultBrowserType")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                    });
                if !has_explicit_engine && proj_picked.is_some() {
                    map.insert(
                        "engine".to_string(),
                        serde_json::Value::String(engine_kind_to_str(kind).to_string()),
                    );
                }
            }
            Ok(Some(kind))
        }
        Err(err) => {
            if validate_unsupported {
                Err(err)
            } else {
                Ok(None)
            }
        }
    }
}

/// Lexically normalizes `.` and `..` components without touching the filesystem.
fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    None | Some(Component::RootDir) | Some(Component::Prefix(_))
                ) {
                    out.pop();
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Returns the canonicalized form of `path`, or of its nearest existing ancestor if `path`
/// does not exist yet (e.g. a per-project `outputDir` that will be created at runtime).
fn canonicalize_nearest_existing(path: &Path) -> Option<PathBuf> {
    let mut cur = Some(path);
    while let Some(p) = cur {
        if p.exists() {
            return p.canonicalize().ok();
        }
        cur = p.parent();
    }
    None
}

/// Resolves a per-project `testDir` or `outputDir` relative to `config_dir`, rejecting NUL
/// bytes, relative `..` escape outside `config_dir`, and symlink traversal outside `config_dir`.
fn resolve_project_dir(
    config_dir: &Path,
    raw: &str,
    field_name: &str,
    project_name: &str,
) -> anyhow::Result<PathBuf> {
    if raw.contains('\0') {
        anyhow::bail!(
            "invalid `{field_name}` in project '{project_name}': NUL byte is not allowed"
        );
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!(
            "invalid `{field_name}` in project '{project_name}': path cannot be empty"
        );
    }
    let canon_root = config_dir
        .canonicalize()
        .unwrap_or_else(|_| config_dir.to_path_buf());
    let raw_path = Path::new(trimmed);

    // Rebase absolute paths written via `path.join(__dirname, ...)` (which on macOS may spell
    // `/var/folders/...` instead of `/private/var/folders/...`) onto `canon_root`.
    let (joined, treat_as_confined) = if raw_path.is_absolute() {
        if let Ok(rel) = raw_path.strip_prefix(config_dir) {
            (canon_root.join(rel), true)
        } else if let Ok(rel) = raw_path.strip_prefix(&canon_root) {
            (canon_root.join(rel), true)
        } else {
            (raw_path.to_path_buf(), false)
        }
    } else {
        (canon_root.join(raw_path), true)
    };

    let normalized = normalize_lexical(&joined);

    if treat_as_confined {
        if !normalized.starts_with(&canon_root) {
            anyhow::bail!(
                "invalid `{field_name}` in project '{project_name}': path '{trimmed}' escapes config directory {}",
                canon_root.display()
            );
        }
        if let Ok(rel) = normalized.strip_prefix(&canon_root) {
            let mut cur = canon_root.clone();
            for comp in rel.components() {
                cur.push(comp);
                if let Ok(meta) = std::fs::symlink_metadata(&cur) {
                    if meta.file_type().is_symlink() {
                        let target_canon = cur.canonicalize().map_err(|_| {
                            anyhow::anyhow!(
                                "invalid `{field_name}` in project '{project_name}': broken symlink '{}'",
                                trimmed
                            )
                        })?;
                        if !target_canon.starts_with(&canon_root) {
                            anyhow::bail!(
                                "invalid `{field_name}` in project '{project_name}': symlink '{}' escapes config directory {}",
                                trimmed,
                                canon_root.display()
                            );
                        }
                    }
                }
            }
        }
        if let Some(existing_canon) = canonicalize_nearest_existing(&normalized) {
            if !existing_canon.starts_with(&canon_root) {
                anyhow::bail!(
                    "invalid `{field_name}` in project '{project_name}': symlink traversal escapes config directory {}",
                    canon_root.display()
                );
            }
        }
        Ok(normalized)
    } else {
        // Explicit absolute path outside `config_dir`: reject any non-system symlink at any
        // existing component (including ancestors of a not-yet-created `outputDir`).
        let mut cur = PathBuf::new();
        for (depth, comp) in normalized.components().enumerate() {
            cur.push(comp);
            // Depth 0 is `/`; depth 1 may be macOS system symlinks (`/tmp`, `/var`, `/etc`).
            if depth >= 2 {
                if let Ok(meta) = std::fs::symlink_metadata(&cur) {
                    if meta.file_type().is_symlink() {
                        anyhow::bail!(
                            "invalid `{field_name}` in project '{project_name}': symlink traversal is not allowed for '{trimmed}'"
                        );
                    }
                }
            }
        }
        if let Some(existing_canon) = canonicalize_nearest_existing(&normalized) {
            if existing_canon.starts_with(&canon_root) {
                return Ok(existing_canon);
            }
        }
        Ok(normalized)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProjectAction {
    Run { ignore_max_failures: bool },
    SkipDependencyFailed { dep: String },
    SkipStopped { is_global_timeout: bool },
    SkipTeardownNotTriggered,
    SkipEmpty,
}

/// Decides whether a scheduled `ProjectRun` should run or be skipped, enforcing Playwright's
/// `projects[].teardown` invariants across setup failure and `--max-failures`.
fn decide_project_action(
    run: &ProjectRun,
    stop_reason: Option<StopReason>,
    started_projects: &HashSet<String>,
    failed_projects: &HashSet<String>,
) -> ProjectAction {
    if matches!(stop_reason, Some(StopReason::GlobalTimeout(_))) {
        return ProjectAction::SkipStopped {
            is_global_timeout: true,
        };
    }

    if run.is_teardown {
        let triggered = run
            .teardown_for
            .iter()
            .any(|setup_name| started_projects.contains(setup_name));
        if !triggered {
            return ProjectAction::SkipTeardownNotTriggered;
        }
        if run.files.is_empty() {
            return ProjectAction::SkipEmpty;
        }
        return ProjectAction::Run {
            ignore_max_failures: true,
        };
    }

    if stop_reason.is_some() {
        return ProjectAction::SkipStopped {
            is_global_timeout: false,
        };
    }

    if run.files.is_empty() {
        return ProjectAction::SkipEmpty;
    }

    if let Some(dep) = run.dependencies.iter().find(|d| failed_projects.contains(*d)) {
        return ProjectAction::SkipDependencyFailed { dep: dep.clone() };
    }

    ProjectAction::Run {
        ignore_max_failures: false,
    }
}

/// 1-based shard selector (`current` in `1..=total`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ShardSpec {
    pub(crate) current: usize,
    pub(crate) total: usize,
}

impl ShardSpec {
    fn new(current: usize, total: usize) -> anyhow::Result<Self> {
        if total == 0 {
            anyhow::bail!("invalid shard '{current}/{total}': total must be >= 1");
        }
        if current == 0 || current > total {
            anyhow::bail!(
                "invalid shard '{current}/{total}': index must be between 1 and {total}"
            );
        }
        Ok(Self { current, total })
    }

    /// Balanced contiguous slice `start..end` of `len` items assigned to this shard.
    /// Every item in `0..len` belongs to exactly one shard across `1..=total`, with the
    /// first `len % total` shards receiving `len / total + 1` items and the rest `len / total`.
    fn range(self, len: usize) -> std::ops::Range<usize> {
        let idx = self.current - 1;
        let base = len / self.total;
        let rem = len % self.total;
        let start = idx * base + idx.min(rem);
        let count = base + usize::from(idx < rem);
        start..start + count
    }
}

fn parse_shard_arg(raw: &str) -> anyhow::Result<ShardSpec> {
    let parts: Vec<&str> = raw.split('/').collect();
    if parts.len() != 2
        || parts[0].is_empty()
        || parts[1].is_empty()
        || !parts[0].bytes().all(|b| b.is_ascii_digit())
        || !parts[1].bytes().all(|b| b.is_ascii_digit())
    {
        anyhow::bail!(
            "invalid --shard value '{raw}': expected 'index/total' with positive integers (e.g. '1/3')"
        );
    }
    let current: usize = parts[0]
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid --shard value '{raw}': index is out of range"))?;
    let total: usize = parts[1]
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid --shard value '{raw}': total is out of range"))?;
    ShardSpec::new(current, total)
}

fn parse_shard_config(val: &serde_json::Value) -> anyhow::Result<Option<ShardSpec>> {
    match val {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Object(map) => {
            let current = map
                .get("current")
                .and_then(|v| v.as_u64())
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "invalid config `shard`: expected `{{ current, total }}` with positive integers"
                    )
                })?;
            let total = map
                .get("total")
                .and_then(|v| v.as_u64())
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "invalid config `shard`: expected `{{ current, total }}` with positive integers"
                    )
                })?;
            Ok(Some(ShardSpec::new(current, total)?))
        }
        _ => anyhow::bail!(
            "invalid config `shard`: expected `{{ current, total }}` or null"
        ),
    }
}

/// Applies `shard` across all non-dependency, non-teardown `(project, file)` pairs in
/// deterministic order. Projects that are active dependencies or teardown projects are
/// excluded from sharding here (their `files` are cleared so the dependency/teardown closure
/// restores them whole if and only if a dependent/setup project still has files on this shard).
/// Returns the names of projects that had files before sharding and were emptied by it.
fn apply_shard(project_runs: &mut [ProjectRun], shard: ShardSpec) -> HashSet<String> {
    let dep_projects = dependencies_to_run_whole(project_runs.iter().filter_map(|p| {
        if p.is_teardown {
            return None;
        }
        Some((p.name.as_deref()?, p.dependencies.as_slice(), !p.files.is_empty()))
    }));

    for run in project_runs.iter_mut() {
        run.files.sort();
    }

    let mut shardable: Vec<(usize, usize)> = Vec::new();
    for (pi, run) in project_runs.iter().enumerate() {
        if run.is_teardown || run.name.as_deref().is_some_and(|n| dep_projects.contains(n)) {
            continue;
        }
        for fi in 0..run.files.len() {
            shardable.push((pi, fi));
        }
    }

    let selected_range = shard.range(shardable.len());
    let mut kept_per_project: Vec<Vec<String>> = vec![Vec::new(); project_runs.len()];
    for &(pi, fi) in &shardable[selected_range] {
        kept_per_project[pi].push(project_runs[pi].files[fi].clone());
    }

    let mut emptied = HashSet::new();
    for (run, kept) in project_runs.iter_mut().zip(kept_per_project) {
        let had_files = !run.files.is_empty();
        run.files = kept;
        if had_files && run.files.is_empty() {
            if let Some(name) = &run.name {
                emptied.insert(name.clone());
            }
        }
    }
    emptied
}

/// Orders `projects` so that every project comes after its dependencies and every `teardown`
/// project comes after its setup project and all transitive dependents of that setup project.
/// Keeps only the selected project (if `only` is `Some`), its transitive dependencies, and
/// any `teardown` projects attached to selected setup projects.
fn order_projects(
    projects: &[LoadedProjectMeta],
    only: Option<&str>,
) -> anyhow::Result<Vec<(usize, LoadedProjectMeta)>> {
    // Names resolve dependencies and teardowns. Configuration positions identify projects,
    // including multiple unnamed entries that share the empty display name.
    let mut by_name = HashMap::new();
    for (i, p) in projects.iter().enumerate() {
        if !p.name.is_empty() && by_name.insert(p.name.as_str(), i).is_some() {
            anyhow::bail!("two projects are named '{}': project names must be unique", p.name);
        }
    }
    if let Some(wanted) = only {
        if !projects.iter().any(|p| p.name == wanted) {
            let mut names: Vec<&str> = by_name.keys().copied().collect();
            names.sort_unstable();
            anyhow::bail!("project '{wanted}' not found. Available projects: {}", names.join(", "));
        }
    }

    let n = projects.len();
    let mut dep_edges: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut teardown_target: Vec<Option<usize>> = vec![None; n];
    for (i, p) in projects.iter().enumerate() {
        for dep in &p.dependencies {
            let Some(&target) = by_name.get(dep.as_str()) else {
                anyhow::bail!("unknown project '{dep}' listed in `dependencies`");
            };
            dep_edges[i].push(target);
        }
        if let Some(td) = p.teardown.as_deref().filter(|s| !s.is_empty()) {
            let Some(&target) = by_name.get(td) else {
                anyhow::bail!(
                    "unknown project '{td}' listed in `teardown` of project '{}'",
                    p.name
                );
            };
            if target == i {
                anyhow::bail!(
                    "project teardown cycle involving '{}': a project cannot be its own teardown",
                    p.name
                );
            }
            teardown_target[i] = Some(target);
        }
    }

    // Validate dependency graph acyclicity first and collect reverse edges to compute
    // transitive dependents of every setup project.
    fn check_dep_cycle(
        idx: usize,
        projects: &[LoadedProjectMeta],
        dep_edges: &[Vec<usize>],
        state: &mut [u8],
    ) -> anyhow::Result<()> {
        match state[idx] {
            2 => return Ok(()),
            1 => anyhow::bail!("project dependency cycle involving '{}'", projects[idx].name),
            _ => {}
        }
        state[idx] = 1;
        for &d in &dep_edges[idx] {
            check_dep_cycle(d, projects, dep_edges, state)?;
        }
        state[idx] = 2;
        Ok(())
    }
    let mut dep_state = vec![0u8; n];
    for i in 0..n {
        check_dep_cycle(i, projects, &dep_edges, &mut dep_state)?;
    }

    // Direct reverse dependency adjacency: rev_deps[u] = projects that directly depend on u.
    let mut rev_deps: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, deps) in dep_edges.iter().enumerate() {
        for &d in deps {
            rev_deps[d].push(i);
        }
    }
    // Transitive dependents of each project i.
    let mut trans_dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    for i in 0..n {
        let mut seen = vec![false; n];
        let mut stack = rev_deps[i].clone();
        while let Some(d) = stack.pop() {
            if !seen[d] {
                seen[d] = true;
                trans_dependents[i].push(d);
                stack.extend_from_slice(&rev_deps[d]);
            }
        }
    }

    // Unified execution predecessor graph: prereqs[v] lists every project u that must finish
    // before v starts.
    let mut prereqs: Vec<Vec<usize>> = dep_edges.clone();
    for i in 0..n {
        if let Some(td) = teardown_target[i] {
            prereqs[td].push(i);
            for &dep_proj in &trans_dependents[i] {
                if dep_proj != td {
                    prereqs[td].push(dep_proj);
                }
                // Inner teardown finishes before outer teardown (LIFO stack unwind).
                if let Some(inner_td) = teardown_target[dep_proj] {
                    if inner_td != td {
                        prereqs[td].push(inner_td);
                    }
                }
            }
        }
    }
    for list in &mut prereqs {
        list.sort_unstable();
        list.dedup();
    }

    // Validate unified dependency + teardown graph acyclicity across all projects.
    fn check_unified_cycle(
        idx: usize,
        projects: &[LoadedProjectMeta],
        prereqs: &[Vec<usize>],
        state: &mut [u8],
    ) -> anyhow::Result<()> {
        match state[idx] {
            2 => return Ok(()),
            1 => anyhow::bail!(
                "project dependency/teardown cycle involving '{}'",
                projects[idx].name
            ),
            _ => {}
        }
        state[idx] = 1;
        for &p in &prereqs[idx] {
            check_unified_cycle(p, projects, prereqs, state)?;
        }
        state[idx] = 2;
        Ok(())
    }
    let mut uni_state = vec![0u8; n];
    for i in 0..n {
        check_unified_cycle(i, projects, &prereqs, &mut uni_state)?;
    }

    // Compute selected project closure (all projects when `only` is None; otherwise `wanted`,
    // its transitive dependencies, and any teardown projects of selected setup projects).
    let mut selected = vec![only.is_none(); n];
    if let Some(wanted) = only {
        let mut queue: Vec<usize> = projects
            .iter()
            .enumerate()
            .filter_map(|(i, p)| (p.name == wanted).then_some(i))
            .collect();
        while let Some(u) = queue.pop() {
            if selected[u] {
                continue;
            }
            selected[u] = true;
            for &d in &dep_edges[u] {
                if !selected[d] {
                    queue.push(d);
                }
            }
            if let Some(td) = teardown_target[u] {
                if !selected[td] {
                    queue.push(td);
                }
            }
        }
    }

    // Topological emit of selected projects respecting `prereqs` (restricted to selected).
    fn emit_topo(
        idx: usize,
        projects: &[LoadedProjectMeta],
        prereqs: &[Vec<usize>],
        selected: &[bool],
        visited: &mut [bool],
        out: &mut Vec<(usize, LoadedProjectMeta)>,
    ) {
        if visited[idx] || !selected[idx] {
            return;
        }
        visited[idx] = true;
        for &p in &prereqs[idx] {
            if selected[p] {
                emit_topo(p, projects, prereqs, selected, visited, out);
            }
        }
        out.push((idx, projects[idx].clone()));
    }

    let mut visited = vec![false; n];
    let mut out = Vec::new();
    for i in 0..n {
        if selected[i] {
            emit_topo(i, projects, &prereqs, &selected, &mut visited, &mut out);
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoadedWebServerMeta {
    command: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    wait: Option<serde_json::Value>,
    #[serde(default)]
    env: HashMap<String, String>,
    #[serde(default = "default_true")]
    reuse_existing_server: bool,
    #[serde(default = "default_ws_timeout")]
    timeout: u64,
}

fn default_true() -> bool {
    true
}

fn default_ws_timeout() -> u64 {
    30_000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkerJobPayload {
    socket_path: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    web_server_origins: Vec<Option<String>>,
    config_path: Option<String>,
    spec_files: Vec<String>,
    grep: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    grep_invert: Option<String>,
    line_filter: Option<u32>,
    line_filters: HashMap<String, Vec<u32>>,
    project_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_index: Option<usize>,
    project_use: Option<serde_json::Value>,
    engine_override: Option<EngineKind>,
    update_snapshots: bool,
    /// CLI `--retries` override (supersedes `project.retries` and `config.retries`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retries: Option<usize>,
    /// Per-project `projects[].retries` override when CLI `--retries` is not set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_retries: Option<usize>,
    forbid_only: bool,
    results_dir: String,
    retention_dir: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    global_hooks: Option<GlobalHooksPayload>,
    /// Playwright's `workerInfo.workerIndex`: unique for each worker process of the run.
    #[serde(default)]
    worker_index: usize,
    #[serde(default)]
    worker_index_stride: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_failures: Option<usize>,
    /// Playwright's `workerInfo.parallelIndex`: the worker's slot, `0..workers`.
    #[serde(default)]
    parallel_index: usize,
    /// Tests a crashed worker already reported: its replacement does not run them again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    exclude_tests: Vec<TestKey>,
    /// When non-empty (`--last-failed`), only run matching tests.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    include_tests: Vec<IncludeTestKey>,
    /// Tests whose worker had to be killed (a blocked event loop): the replacement goes on with
    /// their next attempt, so that `retries` still applies.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    resume_attempts: Vec<ResumeAttempt>,
    /// Load the spec files and report what the filters select, without running anything.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    collect_only: bool,
    /// When true together with `collect_only`, also emit full test descriptors for `--list`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    list_only: bool,
    /// When true together with `collect_only`, emit per-file execution units for parallel scheduling.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    collect_units: bool,
    /// When non-empty, only run tests whose registration `id` is in this list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    only_test_ids: Vec<usize>,
    /// Playwright's `testInfo.repeatEachIndex`: which repetition of its tests the job runs.
    #[serde(default)]
    repeat_each_index: usize,
    /// CLI `--timeout` override (ms), superseding `project.timeout` and `config.timeout`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeout_ms: Option<u64>,
    /// Per-project `projects[].timeout` override (ms) when CLI `--timeout` is not set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_timeout_ms: Option<u64>,
    /// Resolved config metadata (user `config.metadata` merged with `captureGitInfo`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metadata: Option<serde_json::Map<String, serde_json::Value>>,
    /// Matrix cell metadata when run under `--matrix` (LOT-02).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    matrix_cell: Option<MatrixCellMeta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResumeAttempt {
    file: String,
    line: u32,
    title_path: Vec<String>,
    /// The attempt (`testInfo.retry`) to start with.
    attempt: usize,
    /// How the killed attempt failed, reported as is when no retry is left.
    error_message: String,
    duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct IncludeTestKey {
    file: String,
    title_path: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LastFailedEntry {
    file: String,
    title_path: Vec<String>,
    #[serde(default)]
    project_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LastRunState {
    status: String,
    failed_tests: Vec<LastFailedEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListedTest {
    file: String,
    line: u32,
    title: String,
    title_path: Vec<String>,
    #[serde(default)]
    project_name: String,
}

/// Identifies a test of a spec file across worker processes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TestKey {
    file: String,
    line: u32,
    title_path: Vec<String>,
}

impl TestKey {
    fn of(r: &TestResultEvent) -> Self {
        Self { file: r.file.clone(), line: r.line, title_path: r.title_path.clone() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
enum GlobalHookWire {
    Single(String),
    Multiple(Vec<String>),
}

impl GlobalHookWire {
    fn from_resolved(mut items: Vec<String>) -> Option<Self> {
        match items.len() {
            0 => None,
            1 => Some(Self::Single(items.remove(0))),
            _ => Some(Self::Multiple(items)),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct GlobalHooksPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    setup: Option<GlobalHookWire>,
    #[serde(skip_serializing_if = "Option::is_none")]
    teardown: Option<GlobalHookWire>,
}

fn apply_project_job_overrides(
    job: &mut WorkerJobPayload,
    run: &ProjectRun,
    cli_output_dir_set: bool,
) {
    if job.retries.is_none() {
        job.project_retries = run.retries;
    }
    if job.timeout_ms.is_none() {
        job.project_timeout_ms = run.timeout;
    }
    if !cli_output_dir_set {
        if let Some(ref proj_out) = run.output_dir {
            job.results_dir = proj_out.to_string_lossy().to_string();
        }
    }
    if run.unfiltered {
        job.grep = None;
        job.grep_invert = None;
        job.line_filter = None;
        job.line_filters = HashMap::new();
    }
}

/// Everything needed to start a JS process that can import the SDK and the user's files.
#[derive(Clone)]
struct JsLauncher {
    monitor: playright_daemon::top::Reporter,
    runtime_bin: String,
    is_bun: bool,
    node_modules_root: PathBuf,
    pkg_dir: PathBuf,
    /// Optional custom `tsconfig.json` from `config.tsconfig`.
    tsconfig_path: Option<PathBuf>,
    /// Environment exported by the config's `globalSetup`, inherited by every worker.
    extra_env: HashMap<String, String>,
}

fn extract_node_options_conditions(extra_env: &HashMap<String, String>) -> Vec<String> {
    let raw = extra_env
        .get("NODE_OPTIONS")
        .cloned()
        .or_else(|| std::env::var("NODE_OPTIONS").ok())
        .unwrap_or_default();
    let tokens: Vec<&str> = raw.split_whitespace().collect();
    fn strip_quotes(s: &str) -> &str {
        s.strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| s.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(s)
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        if let Some(val) = tok
            .strip_prefix("--conditions=")
            .or_else(|| tok.strip_prefix("-C="))
        {
            let val = strip_quotes(val);
            if !val.is_empty() && !out.iter().any(|c| c == val) {
                out.push(val.to_string());
            }
        } else if (tok == "--conditions" || tok == "-C") && i + 1 < tokens.len() {
            let val = strip_quotes(tokens[i + 1]);
            if !val.is_empty() && !out.iter().any(|c| c == val) {
                out.push(val.to_string());
            }
            i += 1;
        }
        i += 1;
    }
    out
}

impl JsLauncher {
    fn command(&self) -> TokioCommand {
        let mut cmd = TokioCommand::new(&self.runtime_bin);
        cmd.env("NODE_PATH", build_node_path_env(&self.node_modules_root));
        if std::env::var_os("PLAYRIGHT_BINARY_PATH").is_none()
            && !self
                .extra_env
                .iter()
                .any(|(k, _)| k == "PLAYRIGHT_BINARY_PATH")
        {
            if let Ok(exe) = std::env::current_exe() {
                cmd.env("PLAYRIGHT_BINARY_PATH", exe);
            }
        }
        cmd.envs(&self.extra_env);
        if self.is_bun {
            cmd.arg("--no-install");
            for cond in extract_node_options_conditions(&self.extra_env) {
                cmd.arg(format!("--conditions={cond}"));
            }
            if let Some(preload) = bun_preload_path(&self.node_modules_root) {
                cmd.arg("--preload").arg(preload);
            }
            if let Some(ref tc) = self.tsconfig_path {
                cmd.arg("--tsconfig-override").arg(tc);
            }
        } else {
            let pkg_index = resolve_index_entrypoint(&self.pkg_dir, false);
            let pkg_reporter = resolve_reporter_entrypoint(&self.pkg_dir, false);
            cmd.arg(build_node_register_hooks_import_arg(
                &pkg_index,
                &pkg_reporter,
                self.tsconfig_path.as_deref(),
            ));
        }
        cmd
    }
}

const GLOBAL_SETUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// The config's `globalSetup` / `globalTeardown`, hosted in one process that stays alive for
/// the whole run so a teardown function returned by the setup can still be called.
struct GlobalHooksProcess {
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    /// Task forwarding what the process prints; awaited so teardown output is not lost.
    forwarder: Option<tokio::task::JoinHandle<()>>,
    #[cfg(unix)]
    pgid: libc::pid_t,
}

/// Removes a reaper registration when dropped (#92).
struct UntrackOnDrop(crate::reaper::Target);

impl Drop for UntrackOnDrop {
    fn drop(&mut self) {
        crate::reaper::untrack(self.0);
    }
}

/// Prints a line a child process wrote, keeping stdout clean when it carries a machine report.
/// A closed stdout or stderr (`playright test | head`) is ignored, not a panic.
fn forward_line(machine_stdout: bool, line: &str) {
    use std::io::Write;
    let _ = if machine_stdout {
        let mut err = std::io::stderr();
        writeln!(err, "{line}").and_then(|()| err.flush())
    } else {
        let mut out = std::io::stdout();
        writeln!(out, "{line}").and_then(|()| out.flush())
    };
}

/// Unregisters a group from the reaper: this command has dealt with it (#92).
#[cfg(unix)]
fn untrack_group(target: crate::reaper::Target) {
    if let crate::reaper::Target::Group(id) | crate::reaper::Target::TeardownGroup(id) = target {
        if id > 0 {
            crate::reaper::untrack(target);
        }
    }
}

#[cfg(unix)]
fn kill_process_group(pgid: libc::pid_t) {
    if pgid > 0 {
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

async fn shutdown_servers(servers: Vec<UnixStream>) {
    // EOF acknowledges release, so a subsequent run can immediately bind a fixed port.
    for mut stream in servers.into_iter().rev() {
        let _ = stream.shutdown().await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), stream.read_u8()).await;
    }
}

impl GlobalHooksProcess {
    /// Runs the setup and returns once it has finished, with the env vars it exported.
    async fn start(
        launcher: &JsLauncher,
        worker_script: &Path,
        mut job: WorkerJobPayload,
        hooks: GlobalHooksPayload,
        machine_stdout: bool,
    ) -> anyhow::Result<(Self, HashMap<String, String>)> {
        job.global_hooks = Some(hooks);
        let mut cmd = launcher.command();
        cmd.env("PLAYRIGHT_WORKER_JOB", serde_json::to_string(&job)?);
        cmd.arg(worker_script);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        cmd.kill_on_drop(true);
        // Its own process group, so that killing it also stops whatever the setup spawned.
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn()?;
        #[cfg(unix)]
        let pgid = child.id().unwrap_or(0) as libc::pid_t;
        // Until `finish`, whatever the setup started (servers, watchers) lives in this group.
        #[cfg(unix)]
        if pgid > 0 {
            crate::reaper::track(crate::reaper::Target::TeardownGroup(pgid));
        }
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let mut lines = BufReader::new(stdout).lines();
        let mut exported = None;
        // An empty line is held back until the next one is known: the worker writes one right
        // before its marker, and that one is not the setup's output.
        let mut held_blank: Option<String> = None;
        // A setup that never finishes must not hang the run forever.
        let setup_deadline = tokio::time::Instant::now() + GLOBAL_SETUP_TIMEOUT;
        loop {
            let line = match tokio::time::timeout_at(setup_deadline, lines.next_line()).await {
                Ok(Ok(Some(line))) => line,
                Ok(_) => break,
                Err(_) => {
                    #[cfg(unix)]
                    {
                        kill_process_group(pgid);
                        untrack_group(crate::reaper::Target::TeardownGroup(pgid));
                    }
                    let _ = child.kill().await;
                    anyhow::bail!(
                        "globalSetup did not finish within {}s",
                        GLOBAL_SETUP_TIMEOUT.as_secs()
                    );
                }
            };
            // The marker may follow text the setup wrote without a trailing newline.
            if let Some((before, json_str)) = line.split_once("__PR_GLOBAL_READY__:") {
                if let Some(held) = held_blank.take() {
                    // The blank line is the separator the worker writes before its marker.
                    if !before.is_empty() {
                        forward_line(machine_stdout, &held);
                    }
                }
                if !before.is_empty() {
                    forward_line(machine_stdout, before);
                }
                let parsed: serde_json::Value = match serde_json::from_str(json_str) {
                    Ok(v) => v,
                    Err(err) => {
                        #[cfg(unix)]
                        {
                            kill_process_group(pgid);
                            untrack_group(crate::reaper::Target::TeardownGroup(pgid));
                        }
                        let _ = child.kill().await;
                        anyhow::bail!("globalSetup reported an unreadable environment: {err}");
                    }
                };
                exported = Some(
                    parsed["env"]
                        .as_object()
                        .map(|m| {
                            m.iter()
                                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                                .collect::<HashMap<_, _>>()
                        })
                        .unwrap_or_default(),
                );
                break;
            } else {
                if let Some(held) = held_blank.take() {
                    forward_line(machine_stdout, &held);
                }
                if line.is_empty() {
                    held_blank = Some(line);
                } else {
                    forward_line(machine_stdout, &line);
                }
            }
        }
        if let Some(held) = held_blank.take() {
            forward_line(machine_stdout, &held);
        }
        let Some(exported) = exported else {
            let status = child.wait().await;
            // What a failed setup left running is left alone, as before #92.
            #[cfg(unix)]
            untrack_group(crate::reaper::Target::TeardownGroup(pgid));
            anyhow::bail!("globalSetup failed ({})", status?);
        };
        // Keep forwarding whatever the teardown prints later.
        let forwarder = tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                forward_line(machine_stdout, &line);
            }
        });
        Ok((
            Self {
                child,
                stdin,
                forwarder: Some(forwarder),
                #[cfg(unix)]
                pgid,
            },
            exported,
        ))
    }

    /// Signals the process to run the teardown and waits for it. Returns false on failure.
    async fn finish(mut self) -> bool {
        if let Some(mut stdin) = self.stdin.take() {
            use tokio::io::AsyncWriteExt;
            let _ = stdin.write_all(b"\n").await;
            let _ = stdin.shutdown().await;
        }
        let waited = tokio::time::timeout(std::time::Duration::from_secs(120), self.child.wait()).await;
        #[cfg(unix)]
        {
            if waited.is_err() {
                kill_process_group(self.pgid);
            }
            // The teardown is over: from here this command answers for the group itself, as it
            // did before #92. Only a killed command leaves it to the reaper.
            untrack_group(crate::reaper::Target::TeardownGroup(self.pgid));
        }
        // Let the teardown's last lines out before the report is printed.
        if let Some(forwarder) = self.forwarder.take() {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), forwarder).await;
        }
        match waited {
            Ok(Ok(status)) if status.success() => true,
            Ok(Ok(status)) => {
                eprintln!("globalTeardown failed ({status})");
                false
            }
            Ok(Err(err)) => {
                eprintln!("globalTeardown could not be awaited: {err}");
                false
            }
            Err(_) => {
                eprintln!("globalTeardown did not finish within 120s; killing it");
                let _ = self.child.kill().await;
                false
            }
        }
    }
}

/// Runs with several webServers take this lock while they lease them all, so two such runs
/// cannot each hold part of the pool and wait for the rest. Released when the file closes
/// (including when the runner dies).
async fn lock_server_gate(
    paths: &RuntimePaths,
    deadline: Option<tokio::time::Instant>,
) -> anyhow::Result<std::fs::File> {
    use std::os::unix::{fs::OpenOptionsExt, io::AsRawFd};
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(paths.runtime_dir.join("web-server-gate.lock"))?;
    let mut announced = false;
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(file);
        }
        if !announced {
            announced = true;
            eprintln!("[playright] waiting for a webServer slot (another run is starting several servers)");
        }
        anyhow::ensure!(
            deadline.is_none_or(|at| tokio::time::Instant::now() < at),
            "global timeout reached while waiting for a webServer slot"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

fn parse_wait_regex(
    field: &str,
    value: Option<&serde_json::Value>,
) -> anyhow::Result<Option<web_server::RegexSpec>> {
    let Some(v) = value else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    if let Some(s) = v.as_str() {
        return Ok(Some(web_server::RegexSpec {
            source: s.to_string(),
            flags: String::new(),
        }));
    }
    if let Some(obj) = v.as_object() {
        for key in obj.keys() {
            if key != "source" && key != "flags" {
                anyhow::bail!(
                    "unsupported key '{key}' in webServer.wait.{field} regex object"
                );
            }
        }
        let source = obj
            .get("source")
            .and_then(|s| s.as_str())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "webServer.wait.{field} must be a RegExp or string (missing regex source)"
                )
            })?
            .to_string();
        let flags = match obj.get("flags") {
            None | Some(serde_json::Value::Null) => String::new(),
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(_) => anyhow::bail!("webServer.wait.{field} flags must be a string"),
        };
        return Ok(Some(web_server::RegexSpec { source, flags }));
    }
    anyhow::bail!("webServer.wait.{field} must be a RegExp or string");
}

fn parse_webserver_wait(
    raw: Option<&serde_json::Value>,
) -> anyhow::Result<Option<web_server::WaitSpec>> {
    let Some(v) = raw else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let obj = v
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("webServer.wait must be an object with `stdout` and/or `stderr`"))?;
    for key in obj.keys() {
        if key != "stdout" && key != "stderr" {
            anyhow::bail!(
                "unsupported option '{key}' in webServer.wait (supported: stdout, stderr)"
            );
        }
    }
    let stdout = parse_wait_regex("stdout", obj.get("stdout"))?;
    let stderr = parse_wait_regex("stderr", obj.get("stderr"))?;
    anyhow::ensure!(
        stdout.is_some() || stderr.is_some(),
        "webServer.wait must specify at least one of `stdout` or `stderr`"
    );
    Ok(Some(web_server::WaitSpec { stdout, stderr }))
}

async fn lease_server(
    paths: &RuntimePaths,
    cwd: &Path,
    ws: LoadedWebServerMeta,
    held: usize,
    deadline: Option<tokio::time::Instant>,
) -> anyhow::Result<(UnixStream, Address)> {
    if crate::client::is_remote_configured() {
        anyhow::bail!(
            "`webServer` in playright.config is local-only and cannot be leased when targeting a `--remote` daemon; \
             start your app server on the remote host (or disable `webServer`) and retry"
        );
    }
    let mut stream = UnixStream::connect(paths.runtime_dir.join(web_server::SOCKET)).await
        .map_err(|e| anyhow::anyhow!("cannot connect to the webServer manager ({e}). Restart playrightd with `playright daemon stop` and retry"))?;
    anyhow::ensure!(stream.peer_cred()?.uid() == unsafe { libc::geteuid() }, "unexpected webServer manager owner");
    let mut env = std::env::vars_os().collect::<std::collections::BTreeMap<_, _>>();
    // Runner/agent session and terminal-pane identifiers must neither fragment sharing
    // across concurrent agents in the same worktree nor leak the first agent's identity
    // into a shared server. Explicit webServer.env still takes precedence.
    for transient in [
        "AGENT_INDEX",
        "PLAYRIGHT_SESSION",
        "AGENT_SESSION_ID",
        "CLAUDE_SESSION_ID",
        "CODEX_THREAD_ID",
        "TERM_SESSION_ID",
        "ITERM_SESSION_ID",
        "TMUX_PANE",
        "SHLVL",
        "OLDPWD",
        "_",
    ] {
        env.remove(std::ffi::OsStr::new(transient));
    }
    for (key, value) in &ws.env {
        env.insert(key.into(), value.into());
    }
    let wait_spec = parse_webserver_wait(ws.wait.as_ref())?;
    let resolved_url = if let Some(u) = ws.url {
        u
    } else if let Some(p) = ws.port {
        format!("http://localhost:{p}")
    } else if wait_spec.is_some() {
        String::new()
    } else if let Some(p) = ws
        .env
        .get("PORT")
        .and_then(|v| v.parse::<u16>().ok())
        .filter(|&p| p > 0)
    {
        format!("http://localhost:{p}")
    } else {
        anyhow::bail!("webServer must specify `url`, `port`, or `wait`");
    };
    let effective_cwd = match ws.cwd.as_deref() {
        Some(rel) if !rel.is_empty() => cwd.join(rel),
        _ => cwd.to_path_buf(),
    };
    let request = Request {
        cwd: effective_cwd
            .canonicalize()
            .with_context(|| format!("invalid webServer.cwd {}", effective_cwd.display()))?,
        command: ws.command,
        env,
        url: resolved_url,
        reuse_existing: ws.reuse_existing_server,
        timeout_ms: ws.timeout,
        held,
        wait: wait_spec,
    };
    write_frame(&mut stream, MsgPack, &request).await?;
    let mut reply = read_lease_reply(
        &mut stream,
        deadline,
        "global timeout reached while starting webServer",
        "webServer manager disconnected during startup",
    )
    .await?;
    if matches!(reply, Reply::Queued) {
        eprintln!("[playright] waiting for a webServer slot (daemon.max_web_servers)");
        // Dropping the stream (deadline, Ctrl+C, kill) leaves the daemon's queue.
        reply = read_lease_reply(
            &mut stream,
            deadline,
            "global timeout reached while waiting for a webServer slot",
            "webServer manager disconnected while queued",
        )
        .await?;
    }
    match reply {
        Reply::Ready(address) => Ok((stream, address)),
        Reply::Failed(err) => Err(anyhow::anyhow!(err)),
        Reply::Queued => Err(anyhow::anyhow!("unexpected webServer manager reply")),
    }
}

async fn read_lease_reply(
    stream: &mut UnixStream,
    deadline: Option<tokio::time::Instant>,
    timeout_msg: &str,
    eof_msg: &str,
) -> anyhow::Result<Reply> {
    // A reply this runner cannot decode comes from an older daemon that is still running.
    let stale = |e: anyhow::Error| {
        anyhow::anyhow!("unexpected webServer manager reply ({e}). Restart playrightd with `playright daemon stop` and retry")
    };
    let read = read_frame(stream, MsgPack);
    match deadline {
        Some(at) => tokio::time::timeout_at(at, read)
            .await
            .map_err(|_| anyhow::anyhow!("{timeout_msg}"))?,
        None => read.await,
    }
    .map_err(|e| stale(e.into()))?
    .ok_or_else(|| anyhow::anyhow!("{eof_msg}"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestResultEvent {
    #[serde(rename = "type", default = "default_test_result_type")]
    pub(crate) event_type: String,
    pub(crate) file: String,
    pub(crate) line: u32,
    pub(crate) title: String,
    pub(crate) title_path: Vec<String>,
    pub(crate) project_name: String,
    pub(crate) engine: String,
    pub(crate) status: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) retry: usize,
    pub(crate) duration_ms: u64,
    pub(crate) error_message: Option<String>,
    /// `file:line:column` of the statement that failed inside the spec, when known.
    #[serde(default)]
    pub(crate) error_location: Option<String>,
    pub(crate) locator: Option<String>,
    pub(crate) expected: Option<String>,
    pub(crate) actual: Option<String>,
    pub(crate) near_matches: Option<Vec<NearMatchMeta>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) heal_suggestions: Vec<crate::fix_cmd::HealSuggestion>,
    pub(crate) failure_som_path: Option<String>,
    pub(crate) diff_paths: Option<DiffPathsMeta>,
    #[serde(default)]
    pub(crate) telemetry_events: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) attachments: Vec<TestAttachmentMeta>,
    /// Which repetition this is under `--repeat-each` / `repeatEach`; left out when 0, as in
    /// Playwright's reports.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) repeat_each_index: usize,
    /// Structured flake/failure diagnosis derived from the failure capsule (#130).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) diagnosis: Option<crate::flake_diagnosis::FlakeDiagnosis>,
    /// Unique normalized route pathnames visited during the test (used by `--impacted`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) visited_routes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestAttachmentMeta {
    pub(crate) name: String,
    pub(crate) content_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) path: Option<String>,
}

fn default_test_result_type() -> String {
    "test_result".to_string()
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

impl TestResultEvent {
    /// A result for a whole spec file that did not run its tests: titled `<file>: <what>`.
    fn file_entry(cwd: &Path, file: &str, what: &str, project_name: String, status: &str, message: String) -> Self {
        let rel = Path::new(file)
            .strip_prefix(cwd)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| file.to_string());
        Self {
            event_type: "test_result".to_string(),
            file: file.to_string(),
            line: 0,
            title: format!("{rel}: {what}"),
            title_path: Vec::new(),
            project_name,
            engine: String::new(),
            status: status.to_string(),
            retry: 0,
            duration_ms: 0,
            error_message: Some(message),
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
}

/// A worker's `test_begin` event: the test it is running.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TestBegin {
    file: String,
    line: u32,
    title: String,
    title_path: Vec<String>,
    project_name: String,
    engine: String,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

impl TestBegin {
    /// The result of a test whose worker died while running it.
    fn crashed(self, crash: &str) -> TestResultEvent {
        self.failed(crash.to_string(), 0)
    }

    /// The result of a test whose worker had to be killed because its event loop stayed blocked
    /// past the test timeout (e.g. a synchronous infinite loop).
    fn timed_out(self, timeout_ms: u64, duration_ms: u64) -> TestResultEvent {
        self.failed(format!("Test timeout of {timeout_ms}ms exceeded."), duration_ms)
    }

    /// The result of a test the run stopped under (`--max-failures`, `--global-timeout`).
    fn interrupted(self) -> TestResultEvent {
        let mut res = self.failed(
            "Interrupted: the run was stopped (--max-failures or --global-timeout) while this test was running.".to_string(),
            0,
        );
        res.status = "interrupted".to_string();
        res
    }

    fn failed(self, error_message: String, duration_ms: u64) -> TestResultEvent {
        TestResultEvent {
            event_type: "test_result".to_string(),
            file: self.file,
            line: self.line,
            title: self.title,
            title_path: self.title_path,
            project_name: self.project_name,
            engine: self.engine,
            status: "failed".to_string(),
            retry: 0,
            duration_ms,
            error_message: Some(error_message),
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct NearMatchMeta {
    pub(crate) ref_id: u32,
    pub(crate) role: String,
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) test_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) placeholder: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DiffPathsMeta {
    pub(crate) expected: String,
    pub(crate) actual: String,
    pub(crate) diff: Option<String>,
}

fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: `kill(pid, 0)` only probes process existence without sending a signal.
        unsafe { libc::kill(pid as i32, 0) == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) }
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn dir_has_dead_pid_scratch(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let dead_pid = if let Some(rest) = name_str
            .strip_prefix(".playright-")
            .and_then(|s| s.strip_suffix(".tmp"))
        {
            rest.split_once('-')
                .and_then(|(pid, nonce)| (!nonce.is_empty()).then_some(pid))
                .and_then(|p| p.parse::<u32>().ok())
        } else if let Some(rest) = name_str.strip_prefix("pr-") {
            rest.split_once('-')
                .and_then(|(pid, tail)| (!tail.is_empty()).then_some(pid))
                .and_then(|p| p.parse::<u32>().ok())
        } else {
            None
        };
        if let Some(pid) = dead_pid {
            if !pid_is_alive(pid) {
                return true;
            }
        }
    }
    false
}

fn has_dead_pid_scratch(paths: &RuntimePaths) -> bool {
    dir_has_dead_pid_scratch(&paths.runtime_dir)
        || dir_has_dead_pid_scratch(&paths.hibernated_dir)
        || dir_has_dead_pid_scratch(&paths.frames_dir)
        || dir_has_dead_pid_scratch(&paths.chrome_profile_dir)
        || dir_has_dead_pid_scratch(&paths.runtime_dir.join("playright-downloads"))
}

fn run_lock_held(paths: &RuntimePaths) -> bool {
    match std::fs::File::open(&paths.runtime_dir) {
        Ok(f) => f.try_lock().is_err(),
        Err(_) => true,
    }
}

/// Fast-path cooldown + dirty-marker check for §6.3 startup retention collection.
/// Skips a redundant full disk walk ONLY when:
/// - `cfg` is valid and no retention kind sets `max_age_days = 0`,
/// - a clean full collection (no errors, no concurrent run lock) ran < 15s ago,
/// - neither `retention-v1` nor `config.toml` has mtime `>=` the stamp (coarse-mtime safe),
/// - no dead-PID scratch files/dirs exist in managed runtime directories.
fn should_run_startup_retention_collect(paths: &RuntimePaths, cfg: &PlayRightConfig) -> bool {
    const STARTUP_COLLECT_COOLDOWN: Duration = Duration::from_secs(15);
    if cfg.invalid_retention || cfg.retention.values().any(|l| l.max_age_days == Some(0)) {
        return true;
    }
    let stamp = paths.runtime_dir.join(".retention-last-collect");
    let Ok(stamp_mtime) = std::fs::metadata(&stamp).and_then(|m| m.modified()) else {
        return true;
    };
    let Ok(age) = SystemTime::now().duration_since(stamp_mtime) else {
        return true;
    };
    if age >= STARTUP_COLLECT_COOLDOWN {
        return true;
    }
    let index_dir = paths.runtime_dir.join("retention-v1");
    if let Ok(index_mtime) = std::fs::metadata(&index_dir).and_then(|m| m.modified()) {
        if index_mtime >= stamp_mtime {
            return true;
        }
    }
    if let Ok(cfg_mtime) = std::fs::metadata(&paths.config_path).and_then(|m| m.modified()) {
        if cfg_mtime >= stamp_mtime {
            return true;
        }
    }
    has_dead_pid_scratch(paths) || run_lock_held(paths)
}

fn touch_startup_retention_stamp(paths: &RuntimePaths) {
    let stamp = paths.runtime_dir.join(".retention-last-collect");
    let _ = std::fs::write(&stamp, b"1");
}

pub async fn run_test_command(paths: &RuntimePaths, mut opts: TestCmdOpts) -> anyhow::Result<i32> {
    let cli_shard = opts.shard.as_deref().map(parse_shard_arg).transpose()?;
    let parsed_matrix = opts
        .matrix
        .as_deref()
        .map(|raw| {
            parse_matrix_spec(
                raw,
                opts.engine_override,
                cfg!(any(target_os = "macos", target_os = "linux")),
                cfg!(target_os = "macos"),
            )
        })
        .transpose()?;
    if let Some(ref pm) = parsed_matrix {
        for warning in &pm.warnings {
            eprintln!("{warning}");
        }
    }

    // The runner owns globalSetup and workers. The daemon owns webServer groups.
    crate::reaper::start();
    let suite_started = Instant::now();
    paths.ensure_dirs()?;
    // §6.3: startup retention collection runs BEFORE `begin_run`, skipped only for `--list`
    // (which never creates artifacts) and fast-pathed when a recent clean full sweep is still valid.
    let _run = if !opts.list {
        let cfg = PlayRightConfig::load(paths);
        if should_run_startup_retention_collect(paths, &cfg) {
            let other_run_active_before = run_lock_held(paths);
            match retention::collect(paths, &cfg, false) {
                Err(e) => eprintln!("[playright] disk cleanup skipped: {e}"),
                Ok(report) => {
                    // Only stamp cooldown after a clean full collect with no errors and no
                    // concurrent run lock that prevented `Kind::Results` collection.
                    if report.errors == 0 && !other_run_active_before && !run_lock_held(paths) {
                        touch_startup_retention_stamp(paths);
                    }
                }
            }
        }
        Some(retention::begin_run(paths)?)
    } else {
        None
    };

    let cwd = std::env::current_dir()?;
    let pkg_dir = resolve_test_package_dir(&cwd, paths)?;
    // A project an earlier codemod linked keeps a `@playright/test` alias that the next
    // `npm install` prunes together with `.bin/playright`: drop it once the package itself is
    // installed there.
    let project_nm = cwd.join("node_modules");
    if project_nm.join("@crewkit").join("playright").join("package.json").exists() {
        remove_stale_legacy_alias(&project_nm, &pkg_dir);
    }
    let node_modules_root = ensure_runtime_symlink(paths, &pkg_dir)?;
    let (runtime_bin, is_bun) = detect_js_runtime()?;

    let config_path = find_config_path(&cwd, opts.config.as_deref())?;
    let (cfg_meta, prematched_projects) = if let Some(ref cp) = config_path {
        let config_dir_hint = cp.parent().unwrap_or(&cwd);
        let explicit_targets = if opts.targets.is_empty() {
            None
        } else {
            Some(
                discover_specs(&cwd, config_dir_hint, &opts.targets, None, true)
                    .map(|(files, _)| files)
                    .unwrap_or_default(),
            )
        };
        load_config_and_match_metadata(
            paths,
            &runtime_bin,
            is_bun,
            cp,
            &node_modules_root,
            &pkg_dir,
            &cwd,
            explicit_targets.as_deref(),
        )
        .await?
    } else {
        (LoadedConfigMeta::default(), None)
    };

    let cfg_shard = match cfg_meta.shard.as_ref() {
        Some(v) => parse_shard_config(v)?,
        None => None,
    };
    let shard = cli_shard.or(cfg_shard);

    // Ensure warm playrightd is already running before spawning worker processes
    // (`--list` only loads spec files and never touches a browser or webServer).
    if !opts.list {
        let mut requested_launch =
            extract_requested_launch_options(&cfg_meta, opts.project.as_deref());
        // Chromium launch-time options (such as `use.channel: "chrome"`) do not apply when
        // CLI `--browser webkit` / `--engine webkit` explicitly targets a non-Chromium engine.
        if matches!(
            opts.engine_override,
            Some(EngineKind::WebKit | EngineKind::IosSafari)
        ) {
            requested_launch.channel = None;
            requested_launch.executable_path = None;
            requested_launch.devtools = None;
            requested_launch.args = None;
            requested_launch.ignore_default_args = None;
            requested_launch.proxy_server = None;
            requested_launch.proxy_bypass = None;
        }
        ensure_daemon_with_launch_options(paths, &requested_launch).await?;
    }

    use playright_daemon::top::{Phase, Reporter as RunReporter};
    let monitor = if opts.list || crate::client::is_remote_configured() {
        RunReporter::noop()
    } else {
        RunReporter::start(paths)
    };
    let config_dir = config_path
        .as_deref()
        .and_then(|p| p.parent())
        .unwrap_or(&cwd)
        .to_path_buf();
    let tsconfig_path = match cfg_meta.tsconfig.as_deref() {
        Some(raw) => {
            let p = Path::new(raw);
            let resolved = if p.is_absolute() {
                p.to_path_buf()
            } else {
                config_dir.join(p)
            };
            if !resolved.is_file() {
                anyhow::bail!("tsconfig file does not exist: {}", resolved.display());
            }
            Some(resolved)
        }
        None => None,
    };
    let resolved_metadata = if opts.list {
        cfg_meta.metadata.clone().unwrap_or_default()
    } else {
        build_resolved_metadata(
            &config_dir,
            cfg_meta.metadata.as_ref(),
            cfg_meta.capture_git_info.as_ref(),
        )
        .await
    };
    let mut managed_servers = Vec::new();
    let mut web_server_origins = Vec::new();
    let mut extra_env = HashMap::new();
    apply_debug_mode_overrides(&mut opts, &mut extra_env);
    let web_servers: Vec<LoadedWebServerMeta> = if opts.list {
        Vec::new()
    } else {
        match cfg_meta.web_server {
            Some(LoadedWebServerField::Single(ws)) => vec![ws],
            Some(LoadedWebServerField::Multiple(list)) => list,
            None => Vec::new(),
        }
    };
    let single = web_servers.len() == 1;
    // Every run takes its server leases first and worker slots later, and keeps the leases
    // until it ends: a run waiting for workers never waits for a server.
    // A wait for a slot is bounded by --global-timeout.
    let lease_deadline = opts
        .global_timeout
        .or(cfg_meta.global_timeout)
        .filter(|&ms| ms > 0)
        .map(|ms| tokio::time::Instant::now() + std::time::Duration::from_millis(ms));
    let gate = if web_servers.len() > 1 {
        Some(lock_server_gate(paths, lease_deadline).await?)
    } else {
        None
    };
    // Only daemon-managed leases occupy a slot (a user-started server on a fixed port does not).
    let mut held = 0;
    for ws in web_servers {
        let (lease, address) = match lease_server(paths, &config_dir, ws, held, lease_deadline).await {
            Ok(v) => v,
            Err(err) => {
                shutdown_servers(managed_servers).await;
                return Err(err);
            }
        };
        let has_dynamic_origin =
            address.dynamic && address.port > 0 && !address.origin.is_empty();
        if single && has_dynamic_origin {
            extra_env.insert("PORT".to_string(), address.port.to_string());
        }
        for (k, v) in address.captured_env {
            extra_env.insert(k, v);
        }
        web_server_origins.push(has_dynamic_origin.then_some(address.origin));
        held += usize::from(address.managed);
        managed_servers.push(lease);
    }
    drop(gate);

    // Determine & validate project executions early (cycles, unknown teardown, invalid testDir/outputDir)
    // before walking spec files.
    let ordered_projects = match cfg_meta.projects.as_deref() {
        Some(list) => match order_projects(list, opts.project.as_deref()) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("{err}");
                shutdown_servers(managed_servers).await;
                return Ok(1);
            }
        },
        None => Vec::new(),
    };
    let mut resolved_project_dirs: Vec<(Option<PathBuf>, Option<PathBuf>)> =
        Vec::with_capacity(ordered_projects.len());
    for (_, p) in &ordered_projects {
        let proj_test_dir = match p.test_dir.as_deref() {
            Some(raw) => match resolve_project_dir(&config_dir, raw, "testDir", &p.name) {
                Ok(dir) => Some(dir),
                Err(err) => {
                    eprintln!("{err}");
                    shutdown_servers(managed_servers).await;
                    return Ok(1);
                }
            },
            None => None,
        };
        let proj_output_dir = match p.output_dir.as_deref() {
            Some(raw) => match resolve_project_dir(&config_dir, raw, "outputDir", &p.name) {
                Ok(dir) => Some(dir),
                Err(err) => {
                    eprintln!("{err}");
                    shutdown_servers(managed_servers).await;
                    return Ok(1);
                }
            },
            None => None,
        };
        resolved_project_dirs.push((proj_test_dir, proj_output_dir));
    }
    let extra_project_test_dirs: Vec<PathBuf> = resolved_project_dirs
        .iter()
        .filter_map(|(td, _)| td.clone())
        .collect();

    let (mut spec_files, line_filters) = match discover_specs_with_extra_dirs(
        &cwd,
        &config_dir,
        &opts.targets,
        cfg_meta.test_dir.as_deref(),
        &extra_project_test_dirs,
        cfg_meta.has_matchers,
    ) {
        Ok(v) => v,
        Err(err) => {
            shutdown_servers(managed_servers).await;
            return Err(err);
        }
    };

    if let Some(ref git_ref) = opts.only_changed {
        match filter_specs_only_changed(&cwd, git_ref, &spec_files) {
            Ok(filtered) => spec_files = filtered,
            Err(err) => {
                eprintln!("{err}");
                shutdown_servers(managed_servers).await;
                return Ok(1);
            }
        }
    }

    if opts.impacted {
        let total_before = spec_files.len();
        match crate::impact::select_impacted_specs(
            &cwd,
            opts.impact_base.as_deref(),
            opts.impact_map.as_deref(),
            &spec_files,
        ) {
            Ok(sel) => {
                if !opts.json {
                    if let Some(ref trigger) = sel.global_trigger {
                        eprintln!(
                            "Impacted selection: {}/{total_before} specs selected (base: {}, global trigger: {trigger})",
                            sel.selected.len(),
                            sel.base_used,
                        );
                    } else {
                        eprintln!(
                            "Impacted selection: {}/{total_before} specs selected (base: {}, {} changed file(s))",
                            sel.selected.len(),
                            sel.base_used,
                            sel.changed_count,
                        );
                        for (spec_path, why) in sel.reasons.iter().take(10) {
                            let rel = spec_path
                                .strip_prefix(&cwd)
                                .unwrap_or(spec_path)
                                .display();
                            eprintln!("  - {rel}: {}", why.join("; "));
                        }
                        if sel.reasons.len() > 10 {
                            eprintln!("  … and {} more spec(s)", sel.reasons.len() - 10);
                        }
                    }
                }
                spec_files = sel.selected;
            }
            Err(err) => {
                eprintln!("{err}");
                shutdown_servers(managed_servers).await;
                return Ok(1);
            }
        }
    }

    let reporters = if opts.json {
        vec![Reporter::simple("playright-json")]
    } else {
        choose_reporters(
            opts.reporter.as_deref(),
            cfg_meta.reporter.as_ref(),
            &config_dir,
            &cwd,
            |var| std::env::var(var).ok(),
        )
    };
    let machine_stdout = reporters.iter().any(Reporter::writes_to_stdout);
    let slow_tests_cfg = resolve_slow_tests_config(cfg_meta.report_slow_tests.as_ref());
    let list_base = cwd.canonicalize().unwrap_or_else(|_| cwd.clone());
    let live_list: Option<Arc<LiveListReporter>> = reporters
        .iter()
        .any(|r| r.name == "list")
        .then(|| Arc::new(LiveListReporter::new(list_base.clone(), machine_stdout)));
    let cli_output_dir_set = opts.output_dir.is_some();
    let results_dir = match opts.output_dir.as_deref() {
        Some(dir) => cwd.join(dir),
        None => match cfg_meta.output_dir.as_deref() {
            Some(dir) => config_dir.join(dir),
            None => cwd.join("test-results"),
        },
    };

    // Bun's `--tsconfig-override` does not inherit `baseUrl` across `extends`, so when a custom
    // `tsconfig` is configured (and the user did not force Bun via `PLAYRIGHT_JS_RUNTIME`),
    // prefer Node's `registerHooks` resolver if Node >= 22.18.0 is available.
    let (worker_runtime_bin, worker_is_bun) = if tsconfig_path.is_some()
        && is_bun
        && std::env::var("PLAYRIGHT_JS_RUNTIME")
            .ok()
            .map(|v| v.trim().is_empty())
            .unwrap_or(true)
    {
        let path_var = std::env::var_os("PATH").unwrap_or_default();
        let node_opt = std::env::split_paths(&path_var).find_map(|dir| {
            let p = dir.join("node");
            if p.is_file() {
                let s = p.to_string_lossy().to_string();
                if node_meets_min_version(&s).is_ok() {
                    return Some(s);
                }
            }
            None
        });
        match node_opt {
            Some(node_bin) => (node_bin, false),
            None => (runtime_bin.clone(), is_bun),
        }
    } else {
        (runtime_bin.clone(), is_bun)
    };
    let mut launcher = JsLauncher {
        monitor: monitor.clone(),
        runtime_bin: worker_runtime_bin,
        is_bun: worker_is_bun,
        node_modules_root: node_modules_root.clone(),
        pkg_dir: pkg_dir.clone(),
        tsconfig_path,
        extra_env,
    };

    let project_files: Option<HashMap<String, Vec<String>>> = match config_path.as_deref() {
        Some(cp) if cfg_meta.has_matchers => {
            let pre_res = match prematched_projects.as_ref() {
                Some(pre) => match resolve_prematched_files(pre, &spec_files, cp) {
                    Ok(v) => v,
                    Err(err) => {
                        shutdown_servers(managed_servers).await;
                        return Err(err);
                    }
                },
                None => None,
            };
            match pre_res {
                Some(v) => Some(v),
                None => match match_project_files(paths, &launcher, cp, &spec_files).await {
                    Ok(v) => Some(v),
                    Err(err) => {
                        shutdown_servers(managed_servers).await;
                        return Err(err);
                    }
                },
            }
        }
        _ => None,
    };
    // File targets, `file:line`, `--grep`, `--grep-invert`, `--last-failed`, `--only-changed`,
    // and `--shard` narrow what the user asked to run. A project that is only there because
    // another one depends on it (auth setup…) or as its teardown still runs whole.
    let narrowed = !opts.targets.is_empty()
        || opts.grep.is_some()
        || opts.grep_invert.is_some()
        || opts.last_failed
        || opts.only_changed.is_some()
        || opts.impacted
        || shard.is_some();
    let has_dependencies_or_teardowns = ordered_projects
        .iter()
        .any(|(_, p)| !p.dependencies.is_empty() || p.teardown.as_deref().is_some_and(|s| !s.is_empty()));
    let (all_spec_files, all_project_files) = if narrowed
        && has_dependencies_or_teardowns
        && (!opts.targets.is_empty() || opts.only_changed.is_some() || opts.impacted)
    {
        let (all, _) = match discover_specs_with_extra_dirs(
            &cwd,
            &config_dir,
            &[],
            cfg_meta.test_dir.as_deref(),
            &extra_project_test_dirs,
            cfg_meta.has_matchers,
        ) {
            Ok(v) => v,
            Err(err) => {
                shutdown_servers(managed_servers).await;
                return Err(err);
            }
        };
        let matched = match config_path.as_deref() {
            Some(cp) if cfg_meta.has_matchers => {
                let pre_res = match prematched_projects.as_ref() {
                    Some(pre) => match resolve_prematched_files(pre, &all, cp) {
                        Ok(v) => v,
                        Err(err) => {
                            shutdown_servers(managed_servers).await;
                            return Err(err);
                        }
                    },
                    None => None,
                };
                match pre_res {
                    Some(v) => Some(v),
                    None => match match_project_files(paths, &launcher, cp, &all).await {
                        Ok(v) => Some(v),
                        Err(err) => {
                            shutdown_servers(managed_servers).await;
                            return Err(err);
                        }
                    },
                }
            }
            _ => None,
        };
        (all, matched)
    } else {
        (spec_files.clone(), project_files.clone())
    };
    let all_default_files: Vec<String> = match all_project_files.as_ref() {
        Some(map) => map.get("").cloned().unwrap_or_default(),
        None => all_spec_files.iter().map(|f| f.to_string_lossy().to_string()).collect(),
    };
    let default_files: Vec<String> = match project_files.as_ref() {
        // Config-level testMatch/testIgnore, when no project applies.
        Some(map) => map.get("").cloned().unwrap_or_default(),
        None => spec_files.iter().map(|f| f.to_string_lossy().to_string()).collect(),
    };
    let default_base_dir_canon =
        resolve_default_test_dir(&cwd, &config_dir, cfg_meta.test_dir.as_deref())
            .canonicalize()
            .unwrap_or_else(|_| resolve_default_test_dir(&cwd, &config_dir, cfg_meta.test_dir.as_deref()));

    // Map teardown project name -> list of setup project names that target it.
    let mut teardown_for_map: HashMap<String, Vec<String>> = HashMap::new();
    for (_, p) in &ordered_projects {
        if let Some(td) = p.teardown.as_deref().filter(|s| !s.is_empty()) {
            teardown_for_map
                .entry(td.to_string())
                .or_default()
                .push(p.name.clone());
        }
    }

    let filter_files_for_dir = |files: Vec<String>, dir_opt: Option<&Path>| -> Vec<String> {
        let scope = match dir_opt {
            Some(d) => d.canonicalize().unwrap_or_else(|_| d.to_path_buf()),
            None if !extra_project_test_dirs.is_empty() => default_base_dir_canon.clone(),
            None => return files,
        };
        files
            .into_iter()
            .filter(|f| {
                let fp = Path::new(f);
                let canon = fp.canonicalize().unwrap_or_else(|_| fp.to_path_buf());
                canon.starts_with(&scope)
            })
            .collect()
    };

    let mut project_runs: Vec<ProjectRun> = if ordered_projects.is_empty() {
        if !opts.list {
            if let Err(err) = resolve_use_engine_config(
                cfg_meta.r#use.as_ref(),
                None,
                opts.engine_override,
                true,
            ) {
                eprintln!("{err}");
                shutdown_servers(managed_servers).await;
                return Ok(1);
            }
        }
        vec![ProjectRun {
            project_index: None,
            repeat_each: None,
            name: opts.project.clone(),
            r#use: None,
            dependencies: Vec::new(),
            teardown: None,
            teardown_for: Vec::new(),
            is_teardown: false,
            retries: None,
            timeout: None,
            test_dir: None,
            output_dir: None,
            files: default_files,
            all_files: Vec::new(),
            unfiltered: false,
            fully_parallel: cfg_meta.fully_parallel.unwrap_or(false),
            matrix_cell: None,
            engine_override: None,
        }]
    } else {
        let mut runs = Vec::with_capacity(ordered_projects.len());
        for ((index, p), (proj_test_dir, proj_output_dir)) in ordered_projects
            .into_iter()
            .zip(resolved_project_dirs)
        {
            let mut proj_use = p.r#use;
            if let Err(err) = resolve_use_engine_config(
                cfg_meta.r#use.as_ref(),
                Some(&mut proj_use),
                opts.engine_override,
                !opts.list && parsed_matrix.is_none(),
            ) {
                eprintln!("{err}");
                shutdown_servers(managed_servers).await;
                return Ok(1);
            }
            let raw_files = match project_files.as_ref() {
                Some(map) => map.get(&index.to_string()).cloned().unwrap_or_default(),
                None => default_files.clone(),
            };
            let raw_all_files = match all_project_files.as_ref() {
                Some(map) => map.get(&index.to_string()).cloned().unwrap_or_default(),
                None => all_default_files.clone(),
            };
            let files = filter_files_for_dir(raw_files, proj_test_dir.as_deref());
            let all_files = filter_files_for_dir(raw_all_files, proj_test_dir.as_deref());
            let teardown_for = teardown_for_map.remove(&p.name).unwrap_or_default();
            let is_teardown =
                !teardown_for.is_empty() && opts.project.as_deref() != Some(p.name.as_str());
            runs.push(ProjectRun {
                project_index: Some(index),
                repeat_each: p.repeat_each,
                files,
                all_files,
                name: Some(p.name),
                r#use: Some(proj_use),
                dependencies: p.dependencies,
                teardown: p.teardown.filter(|s| !s.is_empty()),
                teardown_for,
                is_teardown,
                retries: p.retries,
                timeout: p.timeout,
                test_dir: proj_test_dir,
                output_dir: proj_output_dir,
                unfiltered: false,
                fully_parallel: p.fully_parallel.or(cfg_meta.fully_parallel).unwrap_or(false),
                matrix_cell: None,
                engine_override: None,
            });
        }
        runs
    };
    let mut matrix_cells_by_project: HashMap<String, MatrixCellMeta> = HashMap::new();
    if let Some(ref pm) = parsed_matrix {
        let (expanded, cell_map) = expand_project_runs_for_matrix(project_runs, &pm.cells);
        project_runs = expanded;
        matrix_cells_by_project = cell_map;
    }
    // `--last-failed`: narrow projects and files to tests that failed on the previous run.
    let mut last_failed_by_project: HashMap<String, Vec<IncludeTestKey>> = HashMap::new();
    if opts.last_failed {
        let last_run = load_last_run(&results_dir);
        let failed_entries = last_run.map(|lr| lr.failed_tests).unwrap_or_default();
        if failed_entries.is_empty() {
            for run in &mut project_runs {
                run.files.clear();
            }
        } else {
            for entry in failed_entries {
                let canon_file = canonical_str(&entry.file);
                last_failed_by_project
                    .entry(entry.project_name.clone())
                    .or_default()
                    .push(IncludeTestKey {
                        file: canon_file,
                        title_path: entry.title_path,
                    });
            }
            for run in &mut project_runs {
                let allowed: HashSet<String> = last_failed_for(&last_failed_by_project, run.name.as_deref())
                    .iter()
                    .map(|e| e.file.clone())
                    .collect();
                run.files.retain(|f| allowed.contains(&canonical_str(f)));
            }
        }
    }

    if project_runs.iter().all(|p| p.files.is_empty()) {
        if project_files.is_some() && !opts.last_failed && opts.only_changed.is_none() && !opts.impacted {
            for name in project_runs.iter().filter_map(|p| p.name.as_deref()) {
                eprintln!("Warning: project '{name}' matched no test files (check its testMatch / testIgnore).");
            }
        }
        if opts.list {
            if opts.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({ "tests": [], "total": 0 }))?
                );
            } else {
                println!("Total: 0 tests in 0 files");
            }
            return Ok(0);
        }
        if opts.pass_with_no_tests {
            if machine_stdout || reporters.iter().any(|r| r.name == "blob" || r.name == "html") {
                for reporter_kind in &reporters {
                    render_report(
                        paths,
                        reporter_kind,
                        &[],
                        suite_started.elapsed().as_millis() as u64,
                        None,
                        &results_dir,
                        &list_base,
                        &cwd,
                        shard,
                        machine_stdout,
                        true,
                        slow_tests_cfg.as_ref(),
                        &resolved_metadata,
                    )?;
                }
            }
            shutdown_servers(managed_servers).await;
            return Ok(0);
        }
        eprintln!("No test files found matching *.spec.ts / *.test.ts (or the configured testMatch)");
        shutdown_servers(managed_servers).await;
        return Ok(1);
    }

    // Projects whose files hold no test the filters (or shard) select: nothing to run or report.
    let mut emptied_by_filters: HashSet<String> = HashSet::new();
    if let Some(shard) = shard {
        emptied_by_filters.extend(apply_shard(&mut project_runs, shard));
        if project_runs.iter().all(|p| p.files.is_empty()) {
            if opts.list {
                if opts.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({ "tests": [], "total": 0 }))?
                    );
                } else {
                    println!("Total: 0 tests in 0 files");
                }
                return Ok(0);
            }
            let elapsed_ms = suite_started.elapsed().as_millis() as u64;
            for reporter_kind in &reporters {
                render_report(
                    paths,
                    reporter_kind,
                    &[],
                    elapsed_ms,
                    None,
                    &results_dir,
                    &list_base,
                    &cwd,
                    Some(shard),
                    machine_stdout,
                    true,
                    slow_tests_cfg.as_ref(),
                    &resolved_metadata,
                )?;
            }
            shutdown_servers(managed_servers).await;
            return Ok(0);
        }
    }

    let mut all_results: Vec<TestResultEvent> = Vec::new();
    let mut worker_crashed = false;
    let worker_script = resolve_worker_entrypoint(&pkg_dir, is_bun);
    let job_template = WorkerJobPayload {
        web_server_origins,
        socket_path: paths.socket_path.to_string_lossy().to_string(),
        config_path: config_path.as_ref().map(|p| p.to_string_lossy().to_string()),
        spec_files: Vec::new(),
        grep: opts.grep.clone(),
        grep_invert: opts.grep_invert.clone(),
        line_filter: None,
        line_filters: line_filters.clone(),
        project_name: None,
        project_index: None,
        project_use: None,
        engine_override: opts.engine_override,
        update_snapshots: opts.update_snapshots,
        retries: opts.retries,
        project_retries: None,
        forbid_only: opts.forbid_only,
        results_dir: results_dir.to_string_lossy().to_string(),
        retention_dir: paths.runtime_dir.canonicalize()?.join("retention-v1"),
        global_hooks: None,
        worker_index: 0,
        worker_index_stride: 1,
        max_failures: None,
        parallel_index: 0,
        exclude_tests: Vec::new(),
        include_tests: Vec::new(),
        resume_attempts: Vec::new(),
        collect_only: false,
        list_only: false,
        collect_units: false,
        only_test_ids: Vec::new(),
        repeat_each_index: 0,
        timeout_ms: opts.timeout_ms,
        project_timeout_ms: None,
        metadata: (!resolved_metadata.is_empty()).then(|| resolved_metadata.clone()),
        matrix_cell: None,
    };

    let has_text_or_line_filter = opts.grep.is_some()
        || opts.grep_invert.is_some()
        || !line_filters.is_empty();

    if opts.list {
        if narrowed && has_dependencies_or_teardowns {
            resolve_dependency_closure(
                &launcher,
                &worker_script,
                &job_template,
                &mut project_runs,
                &mut emptied_by_filters,
                &last_failed_by_project,
                cfg_meta.has_project_grep,
                has_text_or_line_filter,
                opts.last_failed,
            )
            .await;
        }
        let mut listed_all: Vec<ListedTest> = Vec::new();
        let mut unique_files: HashSet<String> = HashSet::new();
        for run in &project_runs {
            if run.files.is_empty() {
                continue;
            }
            let mut job = WorkerJobPayload {
                spec_files: run.files.clone(),
                project_name: run.name.clone(),
                project_index: run.project_index,
                project_use: run.r#use.clone(),
                engine_override: run.engine_override.or(job_template.engine_override),
                matrix_cell: run.matrix_cell.clone(),
                include_tests: if run.unfiltered {
                    Vec::new()
                } else {
                    last_failed_for(&last_failed_by_project, run.name.as_deref())
                },
                collect_only: true,
                list_only: true,
                ..job_template.clone()
            };
            apply_project_job_overrides(&mut job, run, cli_output_dir_set);
            let items = collect_listed_tests(&launcher, &worker_script, &job).await?;
            for item in items {
                unique_files.insert(item.file.clone());
                listed_all.push(item);
            }
        }
        if opts.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "tests": listed_all,
                    "total": listed_all.len(),
                }))?
            );
        } else {
            println!("Listing tests:");
            for t in &listed_all {
                let rel = Path::new(&t.file)
                    .strip_prefix(&cwd)
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| t.file.clone());
                let title_str = t.title_path.join(" › ");
                if t.project_name.is_empty() {
                    println!("  {rel}:{} › {title_str}", t.line);
                } else {
                    println!("  [{}] › {rel}:{} › {title_str}", t.project_name, t.line);
                }
            }
            let n = listed_all.len();
            let f = unique_files.len();
            println!(
                "Total: {n} {} in {f} {}",
                if n == 1 { "test" } else { "tests" },
                if f == 1 { "file" } else { "files" },
            );
        }
        return Ok(0);
    }
    // Shared with the worker slots: a crashed worker's replacement takes the next index.
    let next_worker_index = Arc::new(AtomicUsize::new(0));

    // globalSetup runs once, after the web servers are up and before any worker starts.
    let setup_hooks = match cfg_meta.global_setup {
        Some(h) => match h.into_resolved(&config_dir) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("{err}");
                shutdown_servers(managed_servers).await;
                return Ok(1);
            }
        },
        None => Vec::new(),
    };
    let teardown_hooks = match cfg_meta.global_teardown {
        Some(h) => match h.into_resolved(&config_dir) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("{err}");
                shutdown_servers(managed_servers).await;
                return Ok(1);
            }
        },
        None => Vec::new(),
    };
    let hooks = GlobalHooksPayload {
        setup: GlobalHookWire::from_resolved(setup_hooks),
        teardown: GlobalHookWire::from_resolved(teardown_hooks),
    };
    let mut global_hooks: Option<GlobalHooksProcess> = None;
    if hooks.setup.is_some() || hooks.teardown.is_some() {
        match GlobalHooksProcess::start(&launcher, &worker_script, job_template.clone(), hooks, machine_stdout)
            .await
        {
            Ok((proc_handle, exported)) => {
                launcher.extra_env.extend(exported);
                global_hooks = Some(proc_handle);
            }
            Err(err) => {
                eprintln!("{err}");
                shutdown_servers(managed_servers).await;
                return Ok(1);
            }
        }
    }

    let mut run_whole: Option<HashSet<String>> = None;
    if narrowed && has_dependencies_or_teardowns {
        // As in Playwright, a project brings in its dependencies (and their teardowns) only when
        // the filters leave it a test to run. Files alone tell that for file targets; `--grep`,
        // `--grep-invert`, `file:line`, and project-level `grep`/`grepInvert` need the files
        // loaded (after globalSetup, whose env they may read at import).
        run_whole = Some(
            resolve_dependency_closure(
                &launcher,
                &worker_script,
                &job_template,
                &mut project_runs,
                &mut emptied_by_filters,
                &last_failed_by_project,
                cfg_meta.has_project_grep,
                has_text_or_line_filter,
                opts.last_failed,
            )
            .await,
        );
    }

    // How many times each project runs its tests: its `repeatEach`, else the config's, else 1.
    // As in Playwright, `--repeat-each` replaces that for the projects the run is about, not
    // for those that only run because another one depends on them (or as their teardown).
    let depended_on: HashSet<String> = run_whole.unwrap_or_else(|| {
        let mut whole = dependencies_to_run_whole(project_runs.iter().filter_map(|p| {
            if p.is_teardown {
                return None;
            }
            Some((p.name.as_deref()?, p.dependencies.as_slice(), !p.files.is_empty()))
        }));
        for p in &project_runs {
            if p.is_teardown {
                if let Some(ref name) = p.name {
                    whole.insert(name.clone());
                }
            }
        }
        whole
    });
    let repeat_each_of = |run: &ProjectRun| -> usize {
        let configured = run.repeat_each.or(cfg_meta.repeat_each);
        let cli = if run.name.as_deref().is_some_and(|n| depended_on.contains(n)) { None } else { opts.repeat_each };
        // 0 runs each test once, as in Playwright.
        cli.or(configured).unwrap_or(1).max(1)
    };
    let project_repeats: Vec<usize> = project_runs.iter().map(repeat_each_of).collect();
    let max_repeat = project_repeats.iter().copied().max().unwrap_or(1);

    let any_parallel = cfg_meta.fully_parallel.unwrap_or(false)
        || project_runs.iter().any(|p| p.fully_parallel)
        || project_runs
            .iter()
            .flat_map(|p| &p.files)
            .any(|f| file_may_have_parallel_describe(f));
    let worker_count = opts
        .workers
        .or(cfg_meta.workers)
        .unwrap_or_else(|| {
            if any_parallel {
                4
            } else {
                (spec_files.len() * max_repeat).clamp(1, 4)
            }
        });


    let max_failures = opts.max_failures.or(cfg_meta.max_failures).filter(|&n| n > 0);
    let global_timeout_ms = opts.global_timeout.or(cfg_meta.global_timeout).filter(|&ms| ms > 0);
    let quarantined_set = if opts.quarantine {
        crate::flakes_cmd::load_quarantine_set(&cwd)
    } else {
        HashSet::new()
    };
    // One deadline for the whole run: the wait for web-server slots counts against it.
    let stop = Arc::new(
        RunStopState::new(max_failures, global_timeout_ms, lease_deadline)
            .with_quarantine(cwd.clone(), quarantined_set),
    );

    let mut started_projects: HashSet<String> = HashSet::new();
    let mut failed_projects: HashSet<String> = HashSet::new();
    for (run, repeat_each) in project_runs.into_iter().zip(project_repeats) {
        let ignore_max_failures = match decide_project_action(
            &run,
            stop.reason(),
            &started_projects,
            &failed_projects,
        ) {
            ProjectAction::Run {
                ignore_max_failures,
            } => ignore_max_failures,
            ProjectAction::SkipStopped {
                is_global_timeout: true,
            } => break,
            ProjectAction::SkipStopped {
                is_global_timeout: false,
            } => continue,
            ProjectAction::SkipTeardownNotTriggered => continue,
            ProjectAction::SkipEmpty => {
                let filtered_out = run
                    .name
                    .as_ref()
                    .is_some_and(|n| emptied_by_filters.contains(n));
                if let (Some(name), true, false) =
                    (run.name.as_deref(), project_files.is_some(), filtered_out)
                {
                    eprintln!("Warning: project '{name}' matched no test files (check its testMatch / testIgnore).");
                }
                continue;
            }
            ProjectAction::SkipDependencyFailed { dep } => {
                let name = run.name.clone().unwrap_or_default();
                eprintln!("Project '{name}' skipped: its dependency '{dep}' failed.");
                // Reports must show that these files did not run: one skipped entry per file.
                for file in &run.files {
                    let entry = TestResultEvent::file_entry(
                        &cwd,
                        file,
                        &format!("project skipped: dependency '{dep}' failed"),
                        name.clone(),
                        "skipped",
                        format!("Project '{name}' did not run because its dependency '{dep}' failed."),
                    );
                    if let Some(ref ll) = live_list {
                        ll.on_result(&entry);
                    }
                    all_results.push(entry);
                }
                failed_projects.insert(name);
                continue;
            }
        };
        let parallel_candidates: Vec<String> = if worker_count > 1 {
            if run.fully_parallel {
                run.files.clone()
            } else {
                run.files
                    .iter()
                    .filter(|f| file_may_have_parallel_describe(f))
                    .cloned()
                    .collect()
            }
        } else {
            Vec::new()
        };

        let collected_units = if !parallel_candidates.is_empty() {
            let single_line = if line_filters.len() == 1 && parallel_candidates.len() == 1 {
                line_filters
                    .get(&parallel_candidates[0])
                    .and_then(|v| (v.len() == 1).then(|| v[0]))
            } else {
                None
            };
            let mut collect_job = WorkerJobPayload {
                spec_files: parallel_candidates.clone(),
                line_filter: single_line,
                project_name: run.name.clone(),
                project_index: run.project_index,
                project_use: run.r#use.clone(),
                engine_override: run.engine_override.or(job_template.engine_override),
                matrix_cell: run.matrix_cell.clone(),
                include_tests: if run.unfiltered {
                    Vec::new()
                } else {
                    last_failed_for(&last_failed_by_project, run.name.as_deref())
                },
                collect_only: true,
                collect_units: true,
                ..job_template.clone()
            };
            apply_project_job_overrides(&mut collect_job, &run, cli_output_dir_set);
            collect_execution_units(&launcher, &worker_script, &collect_job).await
        } else {
            None
        };

        let mut jobs = Vec::new();
        if let Some(raw_units) = collected_units {
            let collected_set: HashSet<&str> =
                parallel_candidates.iter().map(String::as_str).collect();
            let units = merge_execution_units(&run.files, &collected_set, raw_units);
            for repeat_each_index in 0..repeat_each {
                for unit in &units {
                    let single_line = if line_filters.len() == 1 {
                        line_filters
                            .get(&unit.file)
                            .and_then(|v| (v.len() == 1).then(|| v[0]))
                    } else {
                        None
                    };
                    let mut job = WorkerJobPayload {
                        spec_files: vec![unit.file.clone()],
                        line_filter: single_line,
                        project_name: run.name.clone(),
                        project_index: run.project_index,
                        project_use: run.r#use.clone(),
                        engine_override: run.engine_override.or(job_template.engine_override),
                        matrix_cell: run.matrix_cell.clone(),
                        include_tests: if run.unfiltered {
                            Vec::new()
                        } else {
                            last_failed_for(&last_failed_by_project, run.name.as_deref())
                        },
                        only_test_ids: unit.test_ids.clone(),
                        repeat_each_index,
                        ..job_template.clone()
                    };
                    apply_project_job_overrides(&mut job, &run, cli_output_dir_set);
                    if ignore_max_failures {
                        job.max_failures = None;
                    }
                    jobs.push(job);
                }
            }
        } else {
            let chunk_count = worker_count.min(run.files.len()).max(1);
            let mut chunks: Vec<Vec<String>> = vec![Vec::new(); chunk_count];
            for (idx, file) in run.files.iter().enumerate() {
                chunks[idx % chunk_count].push(file.clone());
            }

            // One job per chunk and repetition: as in Playwright, a worker runs one repetition.
            for repeat_each_index in 0..repeat_each {
                for chunk in chunks.iter().filter(|c| !c.is_empty()) {
                    let single_line = if line_filters.len() == 1 && chunk.len() == 1 {
                        line_filters
                            .get(&chunk[0])
                            .and_then(|v| (v.len() == 1).then(|| v[0]))
                    } else {
                        None
                    };
                    let mut job = WorkerJobPayload {
                        spec_files: chunk.clone(),
                        line_filter: single_line,
                        project_name: run.name.clone(),
                        project_index: run.project_index,
                        project_use: run.r#use.clone(),
                        engine_override: run.engine_override.or(job_template.engine_override),
                        matrix_cell: run.matrix_cell.clone(),
                        include_tests: if run.unfiltered {
                            Vec::new()
                        } else {
                            last_failed_for(&last_failed_by_project, run.name.as_deref())
                        },
                        repeat_each_index,
                        ..job_template.clone()
                    };
                    apply_project_job_overrides(&mut job, &run, cli_output_dir_set);
                    if ignore_max_failures {
                        job.max_failures = None;
                    }
                    jobs.push(job);
                }
            }
        }

        if jobs.is_empty() {
            continue;
        }

        // Never bail out here: globalTeardown still has to run.
        let requested = worker_count.max(1).min(jobs.len());
        monitor.update(Phase::Waiting, requested);
        let (lease, slots) = if crate::client::is_remote_configured() {
            (None, requested)
        } else {
            let reserve = playright_daemon::budget::reserve(paths, requested);
            let reserved = match stop.global_deadline {
                Some(deadline) => match tokio::time::timeout_at(deadline, reserve).await {
                    Ok(res) => res,
                    Err(_) => {
                        stop.trigger_global_timeout();
                        break;
                    }
                },
                None => reserve.await,
            };
            match reserved {
                Ok((l, s)) => (Some(l), s),
                Err(err) => {
                    eprintln!("Could not reserve test workers: {err}");
                    worker_crashed = true;
                    break;
                }
            }
        };
        monitor.update(Phase::Running, slots);
        let effective_stop = if ignore_max_failures {
            stop.for_teardown()
        } else {
            Arc::clone(&stop)
        };
        let (project_results, crash_msgs) = run_jobs_on_worker_slots(
            &launcher,
            &worker_script,
            &cwd,
            jobs,
            slots,
            machine_stdout,
            &next_worker_index,
            &effective_stop,
            live_list.as_ref(),
        )
        .await;
        drop(lease);
        // Record that this project actually executed (>= 1 test result or worker crash) so its
        // `teardown` project runs even if setup failed, crashed, or tripped `--max-failures`,
        // while a setup project with 0 matching tests under `--grep` does not trigger teardown.
        if !project_results.is_empty() || !crash_msgs.is_empty() {
            if let Some(ref name) = run.name {
                started_projects.insert(name.clone());
            }
        }
        let mut project_failed = project_results
            .iter()
            .any(|r| r.status == "failed" && !stop.is_quarantined(r));
        all_results.extend(project_results);
        for msg in crash_msgs {
            worker_crashed = true;
            project_failed = true;
            eprintln!("{msg}");
        }
        if project_failed {
            if let Some(name) = run.name {
                failed_projects.insert(name);
            }
        }
    }
    let failed_or_skipped_projects = failed_projects.len();

    monitor.update(Phase::Teardown, 0);
    let global_teardown_failed = match global_hooks {
        Some(proc_handle) => !proc_handle.finish().await,
        None => false,
    };

    shutdown_servers(managed_servers).await;

    let elapsed_ms = suite_started.elapsed().as_millis() as u64;
    let needs_rss = reporters
        .iter()
        .any(|r| matches!(r.name.as_str(), "json" | "playright-json" | "blob" | "html"));
    let total_rss_mb = if needs_rss {
        match send_command(paths, "default", Command::Status, false).await {
            Ok(resp) => match resp.data {
                Some(ResponsePayload::Status(st)) => {
                    Some(st.total_rss_bytes as f64 / (1024.0 * 1024.0))
                }
                _ => None,
            },
            Err(_) => None,
        }
    } else {
        None
    };

    for r in &mut all_results {
        if r.diagnosis.is_none() {
            r.diagnosis = crate::flake_diagnosis::diagnose(r);
        }
    }

    crate::fix_cmd::enrich_test_results(&mut all_results);
    save_last_run(&results_dir, &all_results, stop.is_stopped());
    crate::fix_cmd::save_heal_report(&results_dir, &all_results);
    let visual_diff_count = crate::visual_review::save_visual_manifest_with_matrix(
        &results_dir,
        &cwd,
        &all_results,
        &matrix_cells_by_project,
    );
    crate::flakes_cmd::record_run_history_in(&cwd, &results_dir, &all_results);
    crate::impact::record_impact_map_in(&cwd, &results_dir, opts.impact_map.as_deref(), &all_results);

    for reporter_kind in &reporters {
        render_report(
            paths,
            reporter_kind,
            &all_results,
            elapsed_ms,
            total_rss_mb,
            &results_dir,
            &list_base,
            &cwd,
            shard,
            machine_stdout,
            true,
            slow_tests_cfg.as_ref(),
            &resolved_metadata,
        )?;
    }

    let stop_reason = stop.reason();
    match stop_reason {
        Some(StopReason::MaxFailures(limit)) => {
            eprintln!("Testing stopped early after {limit} maximum allowed failures.");
        }
        Some(StopReason::GlobalTimeout(ms)) => {
            eprintln!("Timed out waiting {ms}ms for the entire test run");
        }
        None => {}
    }

    let flaky_count = all_results
        .iter()
        .filter(|r| r.status == "passed" && r.retry > 0 && !stop.is_quarantined(r))
        .count();
    if opts.fail_on_flaky_tests && flaky_count > 0 {
        eprintln!(
            "Failed due to {flaky_count} flaky {} (--fail-on-flaky-tests).",
            if flaky_count == 1 { "test" } else { "tests" }
        );
    }

    let quarantined_failed_count = if opts.quarantine {
        all_results
            .iter()
            .filter(|r| r.status == "failed" && stop.is_quarantined(r))
            .count()
    } else {
        0
    };
    if quarantined_failed_count > 0 && !opts.json && !machine_stdout {
        eprintln!(
            "Quarantined {quarantined_failed_count} failing {} (--quarantine); run `playright flakes` to review.",
            if quarantined_failed_count == 1 { "test" } else { "tests" }
        );
    }

    let any_failed = worker_crashed
        || global_teardown_failed
        || failed_or_skipped_projects > 0
        || stop_reason.is_some()
        || (opts.fail_on_flaky_tests && flaky_count > 0)
        || all_results
            .iter()
            .any(|r| r.status == "failed" && !stop.is_quarantined(r));

    if any_failed && visual_diff_count > 0 && !opts.json && !machine_stdout {
        eprintln!(
            "Visual diffs detected ({visual_diff_count}) — run `playright review` to inspect and accept/reject baselines."
        );
    }

    let html_has_failures = all_results
        .iter()
        .any(|r| r.status == "failed" || r.status == "interrupted");
    if !opts.suppress_html_open && !machine_stdout && std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        if let Some(html_opts) = reporters
            .iter()
            .find(|r| r.name == "html")
            .and_then(|r| r.html_options.as_ref())
        {
            if html_opts.open.should_open(html_has_failures, is_ci_env()) {
                let _ = crate::html_reporter::run_show_report(crate::html_reporter::ShowReportOpts {
                    report_dir: Some(html_opts.output_folder.clone()),
                    host: html_opts.host.clone(),
                    port: html_opts.port,
                    no_open: false,
                })
                .await;
            }
        }
    }

    Ok(if any_failed { 1 } else { 0 })
}

pub struct MergeReportsOpts {
    pub blob_dir: PathBuf,
    pub config: Option<String>,
    pub reporter: Option<String>,
    pub json: bool,
    pub output_dir: Option<String>,
}

/// Merges blob reports from sharded test runs into one combined report (#69).
/// Runs completely offline (never starts or connects to `playrightd`).
/// Matches Playwright's `merge-reports` semantics: exits 0 on successful merge even when
/// merged tests contain failures; exits non-zero only on merge/config/IO errors.
pub async fn run_merge_reports_command(
    paths: &RuntimePaths,
    opts: MergeReportsOpts,
) -> anyhow::Result<i32> {
    let cwd = std::env::current_dir()?;
    let blob_dir = if opts.blob_dir.is_absolute() {
        opts.blob_dir
    } else {
        cwd.join(&opts.blob_dir)
    };

    let mut merged = crate::blob_report::load_and_merge_blobs(&blob_dir)?;
    for r in &mut merged.results {
        if r.diagnosis.is_none() {
            r.diagnosis = crate::flake_diagnosis::diagnose(r);
        }
        if r.heal_suggestions.is_empty() {
            crate::fix_cmd::enrich_test_results(std::slice::from_mut(r));
        }
    }

    // As in Playwright, `merge-reports` only loads a config when `-c` / `--config` is given,
    // so a repo config with `reporter: 'blob'` does not accidentally hijack merging.
    let (cfg_meta, config_dir) = if let Some(ref cfg_arg) = opts.config {
        let cp = find_config_path(&cwd, Some(cfg_arg))?
            .ok_or_else(|| anyhow::anyhow!("config file not found: {cfg_arg}"))?;
        let pkg_dir = resolve_test_package_dir(&cwd, paths)?;
        let node_modules_root = ensure_runtime_symlink(paths, &pkg_dir)?;
        let (runtime_bin, is_bun) = detect_js_runtime()?;
        let meta = load_config_metadata(&runtime_bin, is_bun, &cp, &node_modules_root, &pkg_dir).await?;
        let dir = cp.parent().unwrap_or(&cwd).to_path_buf();
        (meta, dir)
    } else {
        (LoadedConfigMeta::default(), cwd.clone())
    };

    let reporters = if opts.json {
        vec![Reporter::simple("playright-json")]
    } else {
        choose_reporters(
            opts.reporter.as_deref(),
            cfg_meta.reporter.as_ref(),
            &config_dir,
            &cwd,
            |var| std::env::var(var).ok(),
        )
    };
    let machine_stdout = reporters.iter().any(Reporter::writes_to_stdout);
    let slow_tests_cfg = resolve_slow_tests_config(cfg_meta.report_slow_tests.as_ref());
    let list_base = cwd.canonicalize().unwrap_or_else(|_| cwd.clone());
    let results_dir = match opts.output_dir.as_deref() {
        Some(dir) => cwd.join(dir),
        None => match cfg_meta.output_dir.as_deref() {
            Some(dir) => config_dir.join(dir),
            None => cwd.join("test-results"),
        },
    };

    let merge_metadata = cfg_meta.metadata.clone().unwrap_or_default();
    for reporter_kind in &reporters {
        render_report(
            paths,
            reporter_kind,
            &merged.results,
            merged.elapsed_ms,
            merged.total_rss_mb,
            &results_dir,
            &list_base,
            &cwd,
            None,
            machine_stdout,
            false,
            slow_tests_cfg.as_ref(),
            &merge_metadata,
        )?;
    }

    Ok(0)
}

fn build_node_path_env(node_modules_root: &Path) -> std::ffi::OsString {
    let mut entries = vec![node_modules_root.to_path_buf()];
    if let Some(existing) = std::env::var_os("NODE_PATH") {
        entries.extend(std::env::split_paths(&existing));
    }
    std::env::join_paths(entries).unwrap_or_else(|_| node_modules_root.as_os_str().to_os_string())
}

/// Node module hooks for every JS process the runner starts (workers, global hooks, config
/// loading). `__PR_INDEX_JSON__` is replaced with the SDK entry point as a JSON string.
///
/// Specs load as native ESM with type stripping, not through a transpiler as under
/// `@playwright/test`, so besides mapping the SDK's import names and resolving extensionless
/// TypeScript imports, this gives user modules what that transpiled CommonJS had:
/// `__dirname` / `__filename` (global getters answering for the calling module) and JSON
/// imports without `with { type: 'json' }`.
const NODE_REGISTER_HOOKS: &str = r#"import { registerHooks, stripTypeScriptTypes, createRequire } from 'node:module';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
const TARGET_URL = pathToFileURL(__PR_INDEX_JSON__).href;
const REPORTER_TARGET_URL = pathToFileURL(__PR_REPORTER_JSON__).href;
const TSCONFIG_PATH = __PR_TSCONFIG_JSON__;
const PR_SPECS = new Set([
  '@crewkit/playright',
  '@crewkit/playright/test',
  '@playright/test',
  '@playright/test/test',
  '@playwright/test',
  '@playwright/test/test',
  'playwright',
  'playwright/test',
  'playwright-core',
]);
const PR_REPORTER_SPECS = new Set([
  '@crewkit/playright/reporter',
  '@playright/test/reporter',
  '@playwright/test/reporter',
  'playwright/reporter',
]);
function skipJsCommentOrString(src, i) {
  const ch = src[i];
  const next = src[i + 1];
  if (ch === '/' && next === '/') {
    let j = i + 2;
    while (j < src.length && src[j] !== '\n') j++;
    return j;
  }
  if (ch === '/' && next === '*') {
    let j = i + 2;
    while (j + 1 < src.length && !(src[j] === '*' && src[j + 1] === '/')) j++;
    return Math.min(src.length, j + 2);
  }
  if (ch === '\'' || ch === '"') {
    let j = i + 1;
    while (j < src.length) {
      if (src[j] === '\\') { j += 2; continue; }
      if (src[j] === ch) return j + 1;
      j++;
    }
    return src.length;
  }
  if (ch === '`') {
    let j = i + 1;
    while (j < src.length) {
      if (src[j] === '\\') { j += 2; continue; }
      if (src[j] === '`') return j + 1;
      if (src[j] === '$' && src[j + 1] === '{') {
        j += 2;
        let depth = 1;
        while (j < src.length && depth > 0) {
          const nj = skipJsCommentOrString(src, j);
          if (nj > j) { j = nj; continue; }
          if (src[j] === '{') depth++;
          else if (src[j] === '}') depth--;
          j++;
        }
        continue;
      }
      j++;
    }
    return src.length;
  }
  return i;
}
function isIdentChar(ch) {
  return !!ch && /[A-Za-z0-9_$]/.test(ch);
}
function findMatchingDelim(src, openIdx, openCh, closeCh) {
  let depth = 0;
  let i = openIdx;
  while (i < src.length) {
    const ni = skipJsCommentOrString(src, i);
    if (ni > i) { i = ni; continue; }
    if (src[i] === openCh) depth++;
    else if (src[i] === closeCh) {
      depth--;
      if (depth === 0) return i;
    }
    i++;
  }
  return -1;
}
function splitTopLevelParams(params) {
  const parts = [];
  let start = 0;
  let p = 0, b = 0, k = 0, a = 0;
  let i = 0;
  while (i < params.length) {
    const ni = skipJsCommentOrString(params, i);
    if (ni > i) { i = ni; continue; }
    const ch = params[i];
    if (ch === '(') p++;
    else if (ch === ')') p = Math.max(0, p - 1);
    else if (ch === '{') b++;
    else if (ch === '}') b = Math.max(0, b - 1);
    else if (ch === '[') k++;
    else if (ch === ']') k = Math.max(0, k - 1);
    else if (ch === '<') a++;
    else if (ch === '>' && params[i - 1] !== '=') a = Math.max(0, a - 1);
    else if (ch === ',' && p === 0 && b === 0 && k === 0 && a === 0) {
      parts.push(params.slice(start, i));
      start = i + 1;
    }
    i++;
  }
  parts.push(params.slice(start));
  return parts;
}
function findTopLevelSuperCallEnd(body) {
  let depth = 0;
  let i = 0;
  while (i < body.length) {
    const ni = skipJsCommentOrString(body, i);
    if (ni > i) { i = ni; continue; }
    const ch = body[i];
    if (ch === '{') { depth++; i++; continue; }
    if (ch === '}') { depth = Math.max(0, depth - 1); i++; continue; }
    if (
      depth === 0 &&
      body.startsWith('super', i) &&
      !isIdentChar(body[i - 1]) &&
      body[i - 1] !== '.' &&
      !isIdentChar(body[i + 5])
    ) {
      let j = i + 5;
      while (j < body.length && /\s/.test(body[j])) j++;
      if (body[j] === '(') {
        const closeParen = findMatchingDelim(body, j, '(', ')');
        if (closeParen !== -1) {
          let end = closeParen + 1;
          while (end < body.length && (body[end] === ' ' || body[end] === '\t')) end++;
          if (body[end] === ';') end++;
          return end;
        }
      }
    }
    i++;
  }
  return -1;
}
function desugarTsFallback(src) {
  // Lexer-aware desugaring of TypeScript constructor parameter properties
  // (`constructor(public readonly x: T)`) for runtimes (e.g. Node 26+) where
  // `stripTypeScriptTypes` only supports `mode: 'strip'`.
  let out = '';
  let lastEmit = 0;
  let i = 0;
  while (i < src.length) {
    const ni = skipJsCommentOrString(src, i);
    if (ni > i) { i = ni; continue; }
    if (
      src.startsWith('constructor', i) &&
      !isIdentChar(src[i - 1]) &&
      src[i - 1] !== '.' &&
      !isIdentChar(src[i + 11])
    ) {
      let j = i + 11;
      while (j < src.length && /\s/.test(src[j])) j++;
      if (src[j] === '(') {
        const closeParen = findMatchingDelim(src, j, '(', ')');
        if (closeParen !== -1) {
          let k = closeParen + 1;
          while (k < src.length && /\s/.test(src[k])) k++;
          if (src[k] === '{') {
            const closeBrace = findMatchingDelim(src, k, '{', '}');
            if (closeBrace !== -1) {
              const rawParams = src.slice(j + 1, closeParen);
              const paramProps = [];
              const cleaned = splitTopLevelParams(rawParams)
                .map((part) => {
                  const m = part.match(/^(\s*)(?:(?:public|private|protected|override|readonly)\s+)+([A-Za-z_$][\w$]*)([\s\S]*)$/);
                  if (!m) return part;
                  paramProps.push(m[2]);
                  return m[1] + m[2] + m[3];
                })
                .join(',');
              if (paramProps.length > 0) {
                const body = src.slice(k + 1, closeBrace);
                const assigns = paramProps.map((n) => `this.${n} = ${n};`).join(' ');
                const superEnd = findTopLevelSuperCallEnd(body);
                const superSep = superEnd > 0 && body[superEnd - 1] === ';' ? ' ' : '; ';
                const patchedBody = superEnd !== -1
                  ? `${body.slice(0, superEnd)}${superSep}${assigns}${body.slice(superEnd)}`
                  : ` ${assigns}${body}`;
                out += src.slice(lastEmit, j + 1) + cleaned + src.slice(closeParen, k + 1) + patchedBody + '}';
                lastEmit = closeBrace + 1;
                i = closeBrace + 1;
                continue;
              }
            }
          }
        }
      }
    }
    i++;
  }
  out += src.slice(lastEmit);
  return stripTypeScriptTypes(out, { mode: 'strip' });
}
let cachedTsTranspiler = undefined;
function getProjectTsTranspiler(filePath) {
  if (cachedTsTranspiler !== undefined) return cachedTsTranspiler;
  for (const base of [filePath, path.join(process.cwd(), 'package.json')]) {
    try {
      const req = createRequire(base);
      const ts = req('typescript');
      if (ts && typeof ts.transpileModule === 'function') {
        cachedTsTranspiler = (code, fp, isCjs) => ts.transpileModule(code, {
          fileName: fp,
          compilerOptions: {
            target: ts.ScriptTarget?.ES2022 ?? 9,
            module: isCjs ? (ts.ModuleKind?.CommonJS ?? 1) : (ts.ModuleKind?.ESNext ?? 99),
            jsx: fp.endsWith('.tsx') ? (ts.JsxEmit?.ReactJSX ?? 4) : (ts.JsxEmit?.Preserve ?? 1),
            sourceMap: false,
            inlineSourceMap: true,
            inlineSources: true,
          },
        }).outputText;
        return cachedTsTranspiler;
      }
    } catch {}
  }
  cachedTsTranspiler = null;
  return null;
}
function transformFullTypeScript(source, filePath, isCjs) {
  if (!filePath.endsWith('.tsx')) {
    try {
      return stripTypeScriptTypes(source, { mode: 'transform', sourceUrl: filePath });
    } catch {}
  }
  const tsTranspile = getProjectTsTranspiler(filePath);
  if (tsTranspile) {
    return tsTranspile(source, filePath, isCjs);
  }
  return desugarTsFallback(source);
}
function stripJsonc(text) {
  let out = '';
  let i = 0;
  let inStr = false;
  let esc = false;
  while (i < text.length) {
    const ch = text[i];
    const next = text[i + 1];
    if (inStr) {
      out += ch;
      if (esc) { esc = false; }
      else if (ch === '\\') { esc = true; }
      else if (ch === '"') { inStr = false; }
      i++;
    } else if (ch === '"') {
      inStr = true;
      out += ch;
      i++;
    } else if (ch === '/' && next === '/') {
      i += 2;
      while (i < text.length && text[i] !== '\n') i++;
    } else if (ch === '/' && next === '*') {
      i += 2;
      while (i < text.length && !(text[i] === '*' && text[i + 1] === '/')) i++;
      i += 2;
    } else {
      out += ch;
      i++;
    }
  }
  return out.replace(/,\s*([}\]])/g, '$1');
}
function loadTsconfig(filePath, seen = new Set()) {
  const abs = path.resolve(filePath);
  if (seen.has(abs) || !fs.existsSync(abs)) return { baseDir: path.dirname(abs), hasBaseUrl: false, paths: [] };
  seen.add(abs);
  let data;
  try {
    data = JSON.parse(stripJsonc(fs.readFileSync(abs, 'utf8')));
  } catch {
    return { baseDir: path.dirname(abs), hasBaseUrl: false, paths: [] };
  }
  const dir = path.dirname(abs);
  let inherited = { baseDir: dir, hasBaseUrl: false, paths: [] };
  if (typeof data.extends === 'string') {
    const extPath = data.extends;
    if (extPath.startsWith('./') || extPath.startsWith('../') || path.isAbsolute(extPath)) {
      let resolvedExt = path.resolve(dir, extPath);
      if (!fs.existsSync(resolvedExt) && fs.existsSync(resolvedExt + '.json')) resolvedExt += '.json';
      inherited = loadTsconfig(resolvedExt, seen);
    }
  }
  const co = data.compilerOptions || {};
  const hasBaseUrl = typeof co.baseUrl === 'string' || inherited.hasBaseUrl;
  const baseDir = typeof co.baseUrl === 'string' ? path.resolve(dir, co.baseUrl) : (inherited.hasBaseUrl ? inherited.baseDir : dir);
  const rawPaths = co.paths && typeof co.paths === 'object' ? Object.entries(co.paths) : null;
  const paths = rawPaths
    ? rawPaths.map(([pat, targets]) => [pat, Array.isArray(targets) ? targets : [], baseDir])
    : inherited.paths;
  return { baseDir, hasBaseUrl, paths };
}
const TS_CFG = TSCONFIG_PATH ? loadTsconfig(TSCONFIG_PATH) : null;
function resolveTsFile(raw) {
  const candidates = [
    raw,
    raw + '.ts',
    raw + '.tsx',
    raw + '.mts',
    raw + '.cts',
    raw + '.js',
    raw + '.mjs',
    raw + '.json',
    path.join(raw, 'index.ts'),
    path.join(raw, 'index.tsx'),
    path.join(raw, 'index.mts'),
    path.join(raw, 'index.js'),
  ];
  if (raw.endsWith('.js')) candidates.push(raw.slice(0, -3) + '.ts');
  if (raw.endsWith('.mjs')) candidates.push(raw.slice(0, -4) + '.mts');
  if (raw.endsWith('.jsx')) candidates.push(raw.slice(0, -4) + '.tsx');
  for (const c of candidates) {
    try {
      if (fs.statSync(c).isFile()) return c;
    } catch {}
  }
  return null;
}
function resolveTsPathMapping(specifier) {
  if (!TS_CFG) return null;
  if (
    specifier.startsWith('./') || specifier.startsWith('../') || specifier.startsWith('/') ||
    specifier.startsWith('node:') || specifier.startsWith('file:') || specifier.startsWith('data:')
  ) return null;
  for (const [pat, targets, pBase] of TS_CFG.paths) {
    const star = pat.indexOf('*');
    let matched = null;
    if (star === -1) {
      if (specifier === pat) matched = '';
    } else {
      const pre = pat.slice(0, star);
      const suf = pat.slice(star + 1);
      if (specifier.startsWith(pre) && specifier.endsWith(suf) && specifier.length >= pre.length + suf.length) {
        matched = specifier.slice(pre.length, specifier.length - suf.length);
      }
    }
    if (matched !== null) {
      for (const target of targets) {
        const mapped = target.includes('*') ? target.replace('*', matched) : target;
        const found = resolveTsFile(path.resolve(pBase, mapped));
        if (found) return found;
      }
    }
  }
  return null;
}
const isUserFile = (url) => url.startsWith('file:') && !url.includes('/node_modules/');
// The file of whoever is reading the global (`getter`'s caller) when it is the user's own
// ES module; `undefined` for packages, so `typeof __dirname` stays as Node defines it there.
const callerFile = (getter) => {
  const savedPrepare = Error.prepareStackTrace;
  const savedLimit = Error.stackTraceLimit;
  try {
    Error.prepareStackTrace = (_, callSites) => callSites;
    Error.stackTraceLimit = 1;
    const holder = {};
    Error.captureStackTrace(holder, getter);
    const url = holder.stack?.[0]?.getFileName();
    return url && isUserFile(url) ? fileURLToPath(url) : undefined;
  } finally {
    Error.prepareStackTrace = savedPrepare;
    Error.stackTraceLimit = savedLimit;
  }
};
function filenameGetter() {
  return callerFile(filenameGetter);
}
function dirnameGetter() {
  const file = callerFile(dirnameGetter);
  return file === undefined ? undefined : path.dirname(file);
}
// Globals rather than declarations injected into each module: a module's own
// `const __dirname = …` (or any inner-scope one) simply shadows them.
for (const [name, get] of [['__filename', filenameGetter], ['__dirname', dirnameGetter]]) {
  if (!(name in globalThis)) {
    // Assigning it (a suite's own shim for this) replaces the getter with that value.
    const set = (value) => {
      Object.defineProperty(globalThis, name, { value, writable: true, configurable: true, enumerable: true });
    };
    Object.defineProperty(globalThis, name, { get, set, configurable: true, enumerable: false });
  }
}
registerHooks({
  resolve(specifier, ctx, next) {
    if (PR_SPECS.has(specifier)) {
      return { url: TARGET_URL, shortCircuit: true };
    }
    if (PR_REPORTER_SPECS.has(specifier)) {
      return { url: REPORTER_TARGET_URL, shortCircuit: true };
    }
    const mapped = resolveTsPathMapping(specifier);
    if (mapped) {
      const url = pathToFileURL(mapped).href;
      if (ctx.importAttributes?.type === undefined && mapped.endsWith('.json')) {
        return { url, shortCircuit: true, importAttributes: { ...ctx.importAttributes, type: 'json' } };
      }
      return { url, shortCircuit: true };
    }
    try {
      const result = next(specifier, ctx);
      // `import data from './data.json'` with no `with { type: 'json' }`, as transpiled
      // Playwright specs allow.
      if (
        ctx.importAttributes?.type === undefined &&
        result.url.startsWith('file:') &&
        new URL(result.url).pathname.endsWith('.json')
      ) {
        return { ...result, importAttributes: { ...ctx.importAttributes, type: 'json' } };
      }
      return result;
    } catch (err) {
      if (
        TS_CFG?.hasBaseUrl &&
        !specifier.startsWith('./') && !specifier.startsWith('../') && !specifier.startsWith('/') &&
        !specifier.startsWith('node:') && !specifier.startsWith('file:') && !specifier.startsWith('data:')
      ) {
        const found = resolveTsFile(path.resolve(TS_CFG.baseDir, specifier));
        if (found) {
          const url = pathToFileURL(found).href;
          if (ctx.importAttributes?.type === undefined && found.endsWith('.json')) {
            return { url, shortCircuit: true, importAttributes: { ...ctx.importAttributes, type: 'json' } };
          }
          return { url, shortCircuit: true };
        }
      }
      if ((specifier.startsWith('./') || specifier.startsWith('../')) && ctx.parentURL?.startsWith('file:')) {
        const parentDir = path.dirname(fileURLToPath(ctx.parentURL));
        const raw = path.resolve(parentDir, specifier);
        const candidates = [
          raw + '.ts',
          raw + '.tsx',
          raw + '.mts',
          raw + '.cts',
          path.join(raw, 'index.ts'),
          path.join(raw, 'index.tsx'),
          path.join(raw, 'index.mts'),
        ];
        if (raw.endsWith('.js')) candidates.push(raw.slice(0, -3) + '.ts');
        if (raw.endsWith('.mjs')) candidates.push(raw.slice(0, -4) + '.mts');
        if (raw.endsWith('.jsx')) candidates.push(raw.slice(0, -4) + '.tsx');
        for (const c of candidates) {
          if (fs.existsSync(c)) {
            return { url: pathToFileURL(c).href, shortCircuit: true };
          }
        }
      }
      throw err;
    }
  },
  load(url, ctx, next) {
    if (url.startsWith('file:')) {
      const pathname = new URL(url).pathname;
      if (/\.(?:ts|tsx|mts|cts)$/.test(pathname)) {
        const filePath = fileURLToPath(url);
        if (pathname.endsWith('.tsx')) {
          const raw = fs.readFileSync(filePath, 'utf8');
          return { format: 'module', source: transformFullTypeScript(raw, filePath, false), shortCircuit: true };
        }
        const transformUnsupported = (raw, formatHint) => {
          const isCjs =
            formatHint === 'commonjs-typescript' ||
            pathname.endsWith('.cts') ||
            (!pathname.endsWith('.mts') &&
              formatHint !== 'module-typescript' &&
              /\b(?:module\.exports|exports\.[A-Za-z_$]|export\s*=)/.test(raw) &&
              !/^\s*(?:import|export\s+(?:default|const|let|var|function|class|async|type|interface|\{|\*))/m.test(raw));
          return {
            format: isCjs ? 'commonjs' : 'module',
            source: transformFullTypeScript(raw, filePath, isCjs),
            shortCircuit: true,
          };
        };
        try {
          const res = next(url, ctx);
          if (res && (res.format === 'module-typescript' || res.format === 'commonjs-typescript')) {
            const raw =
              res.source != null
                ? (typeof res.source === 'string' ? res.source : Buffer.from(res.source).toString('utf8'))
                : fs.readFileSync(filePath, 'utf8');
            try {
              stripTypeScriptTypes(raw, { mode: 'strip' });
            } catch (err) {
              if (err && err.code === 'ERR_UNSUPPORTED_TYPESCRIPT_SYNTAX') {
                return transformUnsupported(raw, res.format);
              }
              throw err;
            }
          }
          return res;
        } catch (err) {
          if (err && err.code === 'ERR_UNSUPPORTED_TYPESCRIPT_SYNTAX') {
            return transformUnsupported(fs.readFileSync(filePath, 'utf8'), null);
          }
          throw err;
        }
      }
    }
    return next(url, ctx);
  }
});"#;

fn build_node_register_hooks_import_arg(
    pkg_index: &Path,
    pkg_reporter: &Path,
    tsconfig_path: Option<&Path>,
) -> String {
    let index_json = serde_json::to_string(&pkg_index.to_string_lossy().to_string())
        .unwrap_or_else(|_| "\"\"".to_string());
    let reporter_json = serde_json::to_string(&pkg_reporter.to_string_lossy().to_string())
        .unwrap_or_else(|_| "\"\"".to_string());
    let tsconfig_json = match tsconfig_path {
        Some(p) => serde_json::to_string(&p.to_string_lossy().to_string())
            .unwrap_or_else(|_| "null".to_string()),
        None => "null".to_string(),
    };
    let hook_code = NODE_REGISTER_HOOKS
        .replace("__PR_INDEX_JSON__", &index_json)
        .replace("__PR_REPORTER_JSON__", &reporter_json)
        .replace("__PR_TSCONFIG_JSON__", &tsconfig_json);
    format!(
        "--import=data:text/javascript;base64,{}",
        encode_base64(hook_code.as_bytes())
    )
}

const GIT_INFO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
const GIT_DIFF_LIMIT: usize = 100_000;

fn is_ci_env() -> bool {
    std::env::var("CI")
        .ok()
        .map(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"))
        .unwrap_or(false)
}

async fn run_git_capture(dir: &Path, args: &[&str]) -> Option<String> {
    let fut = TokioCommand::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(GIT_INFO_TIMEOUT, fut).await.ok()?.ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn capture_git_commit(dir: &Path) -> Option<serde_json::Value> {
    let raw = run_git_capture(
        dir,
        &["show", "-s", "--format=%H%x00%ct%x00%s%x00%b%x00%an%x00%ae%x00%cn%x00%ce", "HEAD"],
    )
    .await?;
    let fields: Vec<&str> = raw.split('\0').collect();
    if fields.len() < 8 {
        return None;
    }
    let ts_sec = fields[1].trim().parse::<i64>().unwrap_or(0);
    let mut commit = serde_json::Map::new();
    commit.insert("hash".into(), serde_json::json!(fields[0].trim()));
    commit.insert("timestamp".into(), serde_json::json!(ts_sec * 1000));
    commit.insert("subject".into(), serde_json::json!(fields[2]));
    commit.insert("body".into(), serde_json::json!(fields[3].trim_end()));
    commit.insert(
        "author".into(),
        serde_json::json!({ "name": fields[4], "email": fields[5] }),
    );
    commit.insert(
        "committer".into(),
        serde_json::json!({ "name": fields[6], "email": fields[7].trim_end() }),
    );
    if let Some(branch) = run_git_capture(dir, &["rev-parse", "--abbrev-ref", "HEAD"]).await {
        let trimmed = branch.trim();
        if !trimmed.is_empty() && trimmed != "HEAD" {
            commit.insert("branch".into(), serde_json::json!(trimmed));
        }
    }
    Some(serde_json::Value::Object(commit))
}

async fn capture_git_diff(dir: &Path) -> Option<String> {
    let raw = match run_git_capture(dir, &["diff", "HEAD"]).await {
        Some(s) => s,
        None => run_git_capture(dir, &["diff"]).await?,
    };
    if raw.is_empty() {
        return None;
    }
    if raw.len() > GIT_DIFF_LIMIT {
        let mut end = GIT_DIFF_LIMIT;
        while !raw.is_char_boundary(end) {
            end -= 1;
        }
        Some(raw[..end].to_string())
    } else {
        Some(raw)
    }
}

async fn build_resolved_metadata(
    config_dir: &Path,
    user_metadata: Option<&serde_json::Map<String, serde_json::Value>>,
    capture: Option<&CaptureGitInfoConfig>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut map = user_metadata.cloned().unwrap_or_default();
    let want_commit = capture.and_then(|c| c.commit).unwrap_or_else(is_ci_env);
    let want_diff = capture.and_then(|c| c.diff).unwrap_or(false);
    if want_commit && !map.contains_key("gitCommit") {
        if let Some(commit) = capture_git_commit(config_dir).await {
            map.insert("gitCommit".into(), commit);
        }
    }
    if want_diff && !map.contains_key("gitDiff") {
        if let Some(diff) = capture_git_diff(config_dir).await {
            map.insert("gitDiff".into(), serde_json::Value::String(diff));
        }
    }
    map
}

/// The projects that run whole, unfiltered, as Playwright's project closure has it: everything
/// a project with selected tests depends on, transitively. Takes each project's name, its
/// dependencies, and whether the filters leave it a test to run.
fn dependencies_to_run_whole<'a>(
    projects: impl IntoIterator<Item = (&'a str, &'a [String], bool)>,
) -> HashSet<String> {
    let mut deps_of: HashMap<&str, &[String]> = HashMap::new();
    let mut queue: Vec<&str> = Vec::new();
    for (name, deps, selects) in projects {
        deps_of.insert(name, deps);
        if selects {
            queue.extend(deps.iter().map(String::as_str));
        }
    }
    let mut needed: HashSet<String> = HashSet::new();
    while let Some(name) = queue.pop() {
        if needed.insert(name.to_string()) {
            queue.extend(deps_of.get(name).copied().unwrap_or_default().iter().map(String::as_str));
        }
    }
    needed
}

/// Files holding at least one selected test for dependency closure, either shared across
/// projects or collected per project when any project configures `grep`/`grepInvert`.
enum SelectedFiles {
    None,
    Shared(Option<HashSet<String>>),
    PerProject(HashMap<usize, Option<HashSet<String>>>),
}

impl SelectedFiles {
    fn for_project(&self, index: usize) -> Option<&HashSet<String>> {
        match self {
            Self::None => None,
            Self::Shared(set) => set.as_ref(),
            Self::PerProject(map) => map.get(&index).and_then(|s| s.as_ref()),
        }
    }
}

/// Resolves which dependency projects must run whole (unfiltered) because at least one
/// dependent project has selected tests under the active filters, and prunes dependent
/// project files that hold no selected tests. Shared by `--list` and the actual run so they
/// always agree (#117).
#[allow(clippy::too_many_arguments)]
async fn resolve_dependency_closure(
    launcher: &JsLauncher,
    worker_script: &Path,
    job_template: &WorkerJobPayload,
    project_runs: &mut [ProjectRun],
    emptied_by_filters: &mut HashSet<String>,
    last_failed_by_project: &HashMap<String, Vec<IncludeTestKey>>,
    has_project_grep: bool,
    has_text_or_line_filter: bool,
    last_failed: bool,
) -> HashSet<String> {
    let needs_collect = |p: &ProjectRun| {
        !p.is_teardown
            && (!p.dependencies.is_empty()
                || p.teardown.as_deref().is_some_and(|t| !t.is_empty()))
    };
    let selected_files = if has_project_grep || (last_failed && has_text_or_line_filter) {
        let mut per_project = HashMap::new();
        for (index, p) in project_runs.iter().enumerate() {
            if !needs_collect(p) {
                continue;
            }
            let Some(name) = p.name.as_ref() else { continue };
            let collected = if p.files.is_empty() {
                Some(HashSet::new())
            } else {
                let job = WorkerJobPayload {
                    spec_files: p.files.clone(),
                    project_name: Some(name.clone()),
                    project_index: p.project_index,
                    project_use: p.r#use.clone(),
                    engine_override: p.engine_override.or(job_template.engine_override),
                    matrix_cell: p.matrix_cell.clone(),
                    include_tests: last_failed_for(last_failed_by_project, Some(name)),
                    collect_only: true,
                    ..job_template.clone()
                };
                collect_selected_files(launcher, worker_script, &job).await
            };
            per_project.insert(index, collected);
        }
        SelectedFiles::PerProject(per_project)
    } else if has_text_or_line_filter {
        let files: Vec<String> = project_runs
            .iter()
            .filter(|p| needs_collect(p))
            .flat_map(|p| p.files.iter().cloned())
            .collect::<HashSet<String>>()
            .into_iter()
            .collect();
        let job = WorkerJobPayload {
            spec_files: files,
            collect_only: true,
            ..job_template.clone()
        };
        SelectedFiles::Shared(collect_selected_files(launcher, worker_script, &job).await)
    } else {
        SelectedFiles::None
    };

    let needed = dependencies_to_run_whole(project_runs.iter().enumerate().filter_map(|(index, p)| {
        if p.is_teardown {
            return None;
        }
        let name = p.name.as_deref()?;
        let selects = match selected_files.for_project(index) {
            Some(selected) => p.files.iter().any(|f| selected.contains(f)),
            None => !p.files.is_empty(),
        };
        Some((name, p.dependencies.as_slice(), selects))
    }));

    for (index, run) in project_runs.iter_mut().enumerate() {
        if run.name.as_ref().is_some_and(|n| needed.contains(n)) {
            run.files = std::mem::take(&mut run.all_files);
            run.unfiltered = true;
        } else if needs_collect(run) {
            if let Some(selected) = selected_files.for_project(index) {
                // The collect pass loaded these files: a file the filters leave no test in
                // would only start workers (once per repetition) that run nothing.
                let before = run.files.len();
                run.files.retain(|f| selected.contains(f));
                if before > 0 && run.files.is_empty() {
                    if let Some(name) = &run.name {
                        emptied_by_filters.insert(name.clone());
                    }
                }
            }
        }
    }

    // Pull in teardown projects (and any transitive dependencies/teardowns of those teardowns)
    // for every setup project that will actually run on this narrowed slice / shard.
    let needed_teardowns = teardowns_to_run_whole(project_runs, &needed);
    for run in project_runs.iter_mut() {
        if run.name.as_ref().is_some_and(|n| needed_teardowns.contains(n)) {
            run.files = std::mem::take(&mut run.all_files);
            run.unfiltered = true;
        } else if run.is_teardown {
            run.files.clear();
        }
    }

    let mut all_whole = needed;
    all_whole.extend(needed_teardowns);
    all_whole
}

/// Computes teardown projects (and any transitive dependencies/chained teardowns of those
/// teardowns) that must run whole because at least one of their setup projects is active.
fn teardowns_to_run_whole(
    project_runs: &[ProjectRun],
    needed_deps: &HashSet<String>,
) -> HashSet<String> {
    let by_name: HashMap<&str, &ProjectRun> = project_runs
        .iter()
        .filter_map(|p| Some((p.name.as_deref()?, p)))
        .collect();
    let mut queue: Vec<&str> = Vec::new();
    for run in project_runs {
        if run.is_teardown {
            continue;
        }
        let is_active = !run.files.is_empty()
            || run.name.as_deref().is_some_and(|n| needed_deps.contains(n));
        if is_active {
            if let Some(td) = run.teardown.as_deref().filter(|s| !s.is_empty()) {
                queue.push(td);
            }
        }
    }
    let mut needed = HashSet::new();
    while let Some(name) = queue.pop() {
        if needed.insert(name.to_string()) {
            if let Some(run) = by_name.get(name) {
                for dep in &run.dependencies {
                    queue.push(dep.as_str());
                }
                if let Some(td) = run.teardown.as_deref().filter(|s| !s.is_empty()) {
                    queue.push(td);
                }
            }
        }
    }
    needed
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExecutionUnit {
    file: String,
    #[serde(default)]
    test_ids: Vec<usize>,
}

/// Fast text check so non-`fullyParallel` runs only spawn a unit-collection pass for files
/// that might declare `describe.parallel` or `describe.configure({ mode: 'parallel' })`.
fn file_may_have_parallel_describe(path: &str) -> bool {
    let Ok(src) = std::fs::read_to_string(path) else {
        return false;
    };
    src.contains("describe.parallel")
        || (src.contains("describe.configure") && src.contains("parallel"))
}

/// Merges collected per-test/per-group execution units back into `files` order, keeping
/// non-collected files as whole-file units and dropping collected files with zero selected tests.
fn merge_execution_units(
    files: &[String],
    collected_files: &HashSet<&str>,
    collected_units: Vec<ExecutionUnit>,
) -> Vec<ExecutionUnit> {
    let mut by_file: HashMap<String, Vec<ExecutionUnit>> = HashMap::new();
    for unit in collected_units {
        by_file.entry(unit.file.clone()).or_default().push(unit);
    }
    let mut ordered = Vec::new();
    for file in files {
        if collected_files.contains(file.as_str()) {
            if let Some(units) = by_file.remove(file) {
                ordered.extend(units);
            }
        } else {
            ordered.push(ExecutionUnit {
                file: file.clone(),
                test_ids: Vec::new(),
            });
        }
    }
    ordered
}

/// Loads `job.spec_files` in a collect-only worker to split parallel tests into independent
/// execution units while keeping `describe.serial` and default-mode groups atomic (#116).
async fn collect_execution_units(
    launcher: &JsLauncher,
    worker_script: &Path,
    job: &WorkerJobPayload,
) -> Option<Vec<ExecutionUnit>> {
    if job.spec_files.is_empty() {
        return Some(Vec::new());
    }
    let mut cmd = launcher.command();
    cmd.env("PLAYRIGHT_WORKER_JOB", serde_json::to_string(job).ok()?);
    cmd.arg(worker_script);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    let out = tokio::time::timeout(COLLECT_TIMEOUT, cmd.output()).await.ok()?.ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("__PR_COLLECT_UNITS__:"))
        .and_then(|json| serde_json::from_str::<Vec<ExecutionUnit>>(json).ok())
}

/// The spec files of `job` holding at least one test its filters (`.only`, `--grep`,
/// `file:line`) select, found by a worker that loads them and runs nothing. `None` when that
/// worker fails: the caller then takes every file as selected.
async fn collect_selected_files(
    launcher: &JsLauncher,
    worker_script: &Path,
    job: &WorkerJobPayload,
) -> Option<HashSet<String>> {
    if job.spec_files.is_empty() {
        return Some(HashSet::new());
    }
    let fallback = |why: String| {
        eprintln!(
            "Warning: could not list the tests the filters select ({why}); \
             every project with a matching file brings in its dependencies."
        );
        None
    };
    let mut cmd = launcher.command();
    cmd.env("PLAYRIGHT_WORKER_JOB", serde_json::to_string(job).ok()?);
    cmd.arg(worker_script);
    // What the specs print while loading shows once, when they run.
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    let out = match tokio::time::timeout(COLLECT_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(err)) => return fallback(err.to_string()),
        Err(_) => return fallback(format!("loading the spec files took over {}s", COLLECT_TIMEOUT.as_secs())),
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let counts = stdout
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("__PR_COLLECT__:"))
        .and_then(|json| serde_json::from_str::<HashMap<String, usize>>(json).ok());
    match counts {
        Some(counts) if out.status.success() => {
            Some(counts.into_iter().filter(|(_, n)| *n > 0).map(|(f, _)| f).collect())
        }
        _ => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let detail = stderr.trim().lines().last().unwrap_or_default().to_string();
            fallback(format!("{}{}", out.status, if detail.is_empty() { String::new() } else { format!(": {detail}") }))
        }
    }
}

/// How long loading the spec files to see what the filters select may take.
const COLLECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopReason {
    MaxFailures(usize),
    GlobalTimeout(u64),
}

struct RunStopState {
    max_failures: Option<usize>,
    failures: AtomicUsize,
    global_timeout_ms: Option<u64>,
    global_deadline: Option<tokio::time::Instant>,
    reason: Mutex<Option<StopReason>>,
    notify: tokio::sync::Notify,
    quarantine_cwd: PathBuf,
    quarantined: HashSet<String>,
}

impl RunStopState {
    fn new(
        max_failures: Option<usize>,
        global_timeout_ms: Option<u64>,
        started_deadline: Option<tokio::time::Instant>,
    ) -> Self {
        let global_deadline = started_deadline.or_else(|| {
            global_timeout_ms.map(|ms| tokio::time::Instant::now() + std::time::Duration::from_millis(ms))
        });
        Self {
            max_failures,
            failures: AtomicUsize::new(0),
            global_timeout_ms,
            global_deadline,
            reason: Mutex::new(None),
            notify: tokio::sync::Notify::new(),
            quarantine_cwd: PathBuf::new(),
            quarantined: HashSet::new(),
        }
    }

    fn with_quarantine(mut self, cwd: PathBuf, quarantined: HashSet<String>) -> Self {
        self.quarantine_cwd = cwd;
        self.quarantined = quarantined;
        self
    }

    fn is_quarantined(&self, r: &TestResultEvent) -> bool {
        !self.quarantined.is_empty()
            && self
                .quarantined
                .contains(&crate::flakes_cmd::test_id_for(&self.quarantine_cwd, r))
    }

    fn set_reason(&self, new_reason: StopReason) {
        let mut guard = self.reason.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(new_reason);
            drop(guard);
            self.notify.notify_waiters();
        }
    }

    fn record_failure(&self) {
        let count = self.failures.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(limit) = self.max_failures {
            if count >= limit {
                self.set_reason(StopReason::MaxFailures(limit));
            }
        }
    }

    fn trigger_global_timeout(&self) {
        if let Some(ms) = self.global_timeout_ms {
            self.set_reason(StopReason::GlobalTimeout(ms));
        }
    }

    fn reason(&self) -> Option<StopReason> {
        if let Some(deadline) = self.global_deadline {
            if tokio::time::Instant::now() >= deadline {
                self.trigger_global_timeout();
            }
        }
        *self.reason.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_stopped(&self) -> bool {
        self.reason().is_some()
    }

    /// Creates a child stop state for running `projects[].teardown` after `--max-failures`
    /// has already tripped, preserving any `--global-timeout` deadline and quarantine config.
    fn for_teardown(&self) -> Arc<Self> {
        Arc::new(Self {
            max_failures: None,
            failures: AtomicUsize::new(0),
            global_timeout_ms: self.global_timeout_ms,
            global_deadline: self.global_deadline,
            reason: Mutex::new(None),
            notify: tokio::sync::Notify::new(),
            quarantine_cwd: self.quarantine_cwd.clone(),
            quarantined: self.quarantined.clone(),
        })
    }
}

fn canonical_str(p: &str) -> String {
    std::fs::canonicalize(p)
        .unwrap_or_else(|_| PathBuf::from(p))
        .to_string_lossy()
        .to_string()
}

/// The tests that failed last time in a project. Without `projects` in the config the run has
/// no name, while the worker saved its failures under the engine's name: every entry applies.
fn last_failed_for(by_project: &HashMap<String, Vec<IncludeTestKey>>, project: Option<&str>) -> Vec<IncludeTestKey> {
    match project {
        Some(name) => by_project.get(name).cloned().unwrap_or_default(),
        None => by_project.values().flatten().cloned().collect(),
    }
}

fn load_last_run(results_dir: &Path) -> Option<LastRunState> {
    let raw = std::fs::read_to_string(results_dir.join(".last-run.json")).ok()?;
    serde_json::from_str::<LastRunState>(&raw).ok()
}

fn save_last_run(results_dir: &Path, results: &[TestResultEvent], stopped: bool) {
    let failed_tests: Vec<LastFailedEntry> = results
        .iter()
        .filter(|r| (r.status == "failed" || r.status == "interrupted") && !r.title_path.is_empty())
        .map(|r| LastFailedEntry {
            file: r.file.clone(),
            title_path: r.title_path.clone(),
            project_name: r.project_name.clone(),
        })
        .collect();
    let state = LastRunState {
        status: if !failed_tests.is_empty() {
            "failed".to_string()
        } else if stopped {
            // The run stopped (`--max-failures`, `--global-timeout`) before it could say "passed".
            "interrupted".to_string()
        } else {
            "passed".to_string()
        },
        failed_tests,
    };
    if std::fs::create_dir_all(results_dir).is_ok() {
        if let Ok(json) = serde_json::to_string_pretty(&state) {
            let _ = std::fs::write(results_dir.join(".last-run.json"), json);
        }
    }
}

fn filter_specs_only_changed(cwd: &Path, git_ref: &str, specs: &[PathBuf]) -> anyhow::Result<Vec<PathBuf>> {
    let root_out = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .output()
        .map_err(|e| anyhow::anyhow!("--only-changed requires git: {e}"))?;
    if !root_out.status.success() {
        anyhow::bail!("--only-changed requires a git repository");
    }
    let repo_root = PathBuf::from(String::from_utf8_lossy(&root_out.stdout).trim());

    let diff_out = std::process::Command::new("git")
        .args(["diff", "--name-only", git_ref])
        .current_dir(cwd)
        .output()
        .map_err(|e| anyhow::anyhow!("failed to run git diff for --only-changed: {e}"))?;
    if !diff_out.status.success() {
        let stderr = String::from_utf8_lossy(&diff_out.stderr);
        anyhow::bail!("git diff --name-only {git_ref} failed: {}", stderr.trim());
    }
    let untracked_out = std::process::Command::new("git")
        .args(["ls-files", "--others", "--exclude-standard", "--full-name", "--", ":/"])
        .current_dir(cwd)
        .output()?;
    if !untracked_out.status.success() {
        let stderr = String::from_utf8_lossy(&untracked_out.stderr);
        anyhow::bail!("git ls-files --others failed: {}", stderr.trim());
    }

    let mut changed_paths: HashSet<PathBuf> = HashSet::new();
    for buf in [diff_out.stdout, untracked_out.stdout] {
        for line in String::from_utf8_lossy(&buf).lines() {
            let rel = line.trim();
            if rel.is_empty() {
                continue;
            }
            let abs = repo_root.join(rel);
            changed_paths.insert(std::fs::canonicalize(&abs).unwrap_or(abs));
        }
    }

    let changed_stems: Vec<String> = changed_paths
        .iter()
        .filter_map(|p| p.file_stem().and_then(|s| s.to_str()).map(|s| s.to_string()))
        .collect();

    let mut kept = Vec::new();
    for spec in specs {
        let canon = std::fs::canonicalize(spec).unwrap_or_else(|_| spec.clone());
        if changed_paths.contains(&canon) {
            kept.push(spec.clone());
            continue;
        }
        // Also keep specs that statically import a changed helper file.
        if !changed_stems.is_empty() {
            if let Ok(content) = std::fs::read_to_string(spec) {
                let imports_changed = changed_stems.iter().any(|stem| {
                    content.contains(&format!("/{stem}'"))
                        || content.contains(&format!("/{stem}\""))
                        || content.contains(&format!("/{stem}."))
                });
                if imports_changed {
                    kept.push(spec.clone());
                }
            }
        }
    }
    Ok(kept)
}

async fn collect_listed_tests(
    launcher: &JsLauncher,
    worker_script: &Path,
    job: &WorkerJobPayload,
) -> anyhow::Result<Vec<ListedTest>> {
    if job.spec_files.is_empty() {
        return Ok(Vec::new());
    }
    let mut cmd = launcher.command();
    cmd.env("PLAYRIGHT_WORKER_JOB", serde_json::to_string(job)?);
    cmd.arg(worker_script);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    let out = tokio::time::timeout(COLLECT_TIMEOUT, cmd.output())
        .await
        .map_err(|_| anyhow::anyhow!("listing tests timed out after {}s", COLLECT_TIMEOUT.as_secs()))??;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let items = stdout
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("__PR_COLLECT_TESTS__:"))
        .and_then(|json| serde_json::from_str::<Vec<ListedTest>>(json).ok());
    match items {
        Some(list) if out.status.success() => Ok(list),
        _ => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            anyhow::bail!("failed to list tests ({}): {}", out.status, stderr.trim());
        }
    }
}

/// Best-effort lookup of prior spec-file durations from `.playright/history.jsonl`
/// so multi-unit / parallel queues schedule longest jobs first (LPT) to minimize tail latency.
fn load_prior_file_durations(cwd: &Path) -> HashMap<String, u64> {
    let history_path = crate::flakes_cmd::history_path_for(cwd);
    let Ok(raw) = std::fs::read_to_string(&history_path) else {
        return HashMap::new();
    };
    let mut totals: HashMap<String, u64> = HashMap::new();
    // Only scan the most recent 5 runs to keep startup instant.
    for line in raw.lines().rev().take(5) {
        let Ok(val) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let Some(tests) = val.get("tests").and_then(serde_json::Value::as_array) else {
            continue;
        };
        let mut run_totals: HashMap<String, u64> = HashMap::new();
        for t in tests {
            let Some(file) = t.get("file").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let dur = t
                .get("durationMs")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            *run_totals.entry(file.replace('\\', "/")).or_insert(0) += dur;
        }
        for (file, dur) in run_totals {
            totals
                .entry(file)
                .and_modify(|cur| *cur = (*cur).max(dur))
                .or_insert(dur);
        }
    }
    totals
}

fn estimate_job_duration_ms(job: &WorkerJobPayload, cwd: &Path, prior: &HashMap<String, u64>) -> u64 {
    if prior.is_empty() {
        return 0;
    }
    let mut total = 0u64;
    for f in &job.spec_files {
        let p = Path::new(f);
        let rel = p
            .strip_prefix(cwd)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/");
        if let Some(&ms) = prior.get(&rel).or_else(|| prior.get(f.as_str())) {
            total = total.saturating_add(ms);
        }
    }
    total
}

/// Runs `jobs` on at most `slots` workers at a time: each slot (its `parallelIndex`) takes the
/// next job from a dynamic work-stealing queue (LPT-ordered by prior duration when available),
/// reusing a persistent JS worker process (`PLAYRIGHT_WORKER_PERSISTENT=1`) across jobs on the
/// same slot while recycling cleanly on crash, timeout, or scope change.
#[allow(clippy::too_many_arguments)]
async fn run_jobs_on_worker_slots(
    launcher: &JsLauncher,
    worker_script: &Path,
    cwd: &Path,
    jobs: Vec<WorkerJobPayload>,
    slots: usize,
    machine_stdout: bool,
    next_worker_index: &Arc<AtomicUsize>,
    stop: &Arc<RunStopState>,
    live_list: Option<&Arc<LiveListReporter>>,
) -> (Vec<TestResultEvent>, Vec<String>) {
    type JobOutcome = (usize, Vec<TestResultEvent>, Vec<String>);
    type JobQueue = Mutex<VecDeque<(usize, WorkerJobPayload)>>;
    let stride = slots.max(1);
    // Route `--max-failures` / `-x` runs through one-shot workers so PR #230's
    // 1-byte stdin failure-decision handshake never collides with persistent NDJSON stdin.
    let use_persistent_pool = jobs.len() > stride && stop.max_failures.is_none();

    let mut indexed_jobs: Vec<(usize, WorkerJobPayload)> = jobs.into_iter().enumerate().collect();
    if indexed_jobs.len() > 1 && stride > 1 {
        let prior = load_prior_file_durations(cwd);
        if !prior.is_empty() {
            indexed_jobs.sort_by(|(seq_a, job_a), (seq_b, job_b)| {
                let da = estimate_job_duration_ms(job_a, cwd, &prior);
                let db = estimate_job_duration_ms(job_b, cwd, &prior);
                db.cmp(&da).then_with(|| seq_a.cmp(seq_b))
            });
        }
    }

    fn take_raw(
        queue: &JobQueue,
        parallel_index: usize,
        stride: usize,
    ) -> Option<(usize, WorkerJobPayload)> {
        let (seq, mut job) = queue.lock().unwrap_or_else(|e| e.into_inner()).pop_front()?;
        job.worker_index_stride = stride;
        job.parallel_index = parallel_index;
        Some((seq, job))
    }

    let queue: Arc<JobQueue> = Arc::new(Mutex::new(indexed_jobs.into_iter().collect()));
    let mut join_handles = Vec::new();
    // Each slot owns one residue class for the duration of this project.
    // Worker fixture pools and crash replacements both advance its sequence.
    let base = next_worker_index.load(Ordering::Relaxed);
    for parallel_index in 0..stride {
        if stop.is_stopped() {
            break;
        }
        // Each slot's first job is taken here, in slot order: worker indexes follow the slots.
        let slot_index = AtomicUsize::new(base + parallel_index);
        let Some((first_seq, mut first_job)) = take_raw(&queue, parallel_index, stride) else {
            break;
        };
        first_job.worker_index = slot_index.fetch_add(stride, Ordering::Relaxed);
        let (launcher, worker_script, cwd) =
            (launcher.clone(), worker_script.to_path_buf(), cwd.to_path_buf());
        let (queue, next_worker_index, stop) =
            (queue.clone(), next_worker_index.clone(), stop.clone());
        let live_list = live_list.cloned();
        join_handles.push(tokio::spawn(async move {
            let mut outcomes: Vec<JobOutcome> = Vec::new();
            let mut pooled_worker: Option<PersistentWorker> = None;
            let mut slot_shutdown_errors: Vec<String> = Vec::new();
            let mut next = Some((first_seq, first_job));
            while let Some((seq, mut job)) = next {
                if stop.is_stopped() {
                    break;
                }
                if let Some(existing) = pooled_worker.as_ref() {
                    if existing.scope_key != worker_scope_key(&job)
                        || job.repeat_each_index > 0
                        || !job.resume_attempts.is_empty()
                    {
                        if let Some(old) = pooled_worker.take() {
                            if let Some(err) = old.shutdown(machine_stdout).await {
                                slot_shutdown_errors.push(err);
                            }
                        }
                        job.worker_index = slot_index.fetch_add(stride, Ordering::Relaxed);
                    } else {
                        // Preserve Playwright workerIndex for the live worker process.
                        job.worker_index = existing.worker_index;
                    }
                }
                let repeat_each_index = job.repeat_each_index;
                let (mut results, crashes) = run_worker_slot(
                    &launcher,
                    &worker_script,
                    &cwd,
                    job,
                    machine_stdout,
                    &slot_index,
                    &stop,
                    live_list.as_deref(),
                    use_persistent_pool,
                    &mut pooled_worker,
                )
                .await;
                for r in &mut results {
                    r.repeat_each_index = repeat_each_index;
                }
                outcomes.push((seq, results, crashes));
                if stop.is_stopped() {
                    break;
                }
                next = take_raw(&queue, parallel_index, stride).map(|(next_seq, mut next_job)| {
                    if pooled_worker.is_none() {
                        next_job.worker_index = slot_index.fetch_add(stride, Ordering::Relaxed);
                    }
                    (next_seq, next_job)
                });
            }
            if let Some(worker) = pooled_worker.take() {
                if let Some(err) = worker.shutdown(machine_stdout).await {
                    slot_shutdown_errors.push(err);
                }
            }
            next_worker_index.fetch_max(
                slot_index.load(Ordering::Relaxed).saturating_sub(stride).saturating_add(1),
                Ordering::Relaxed,
            );
            (outcomes, slot_shutdown_errors)
        }));
    }
    let mut outcomes: Vec<JobOutcome> = Vec::new();
    let mut task_failures = Vec::new();
    for h in join_handles {
        match h.await {
            Ok((v, shutdown_errs)) => {
                outcomes.extend(v);
                task_failures.extend(shutdown_errs);
            }
            Err(err) => task_failures.push(format!("worker task failed: {err}")),
        }
    }
    outcomes.sort_by_key(|(seq, _, _)| *seq);
    let mut results = Vec::new();
    let mut crash_msgs = Vec::new();
    for (_, r, c) in outcomes {
        results.extend(r);
        crash_msgs.extend(c);
    }
    crash_msgs.extend(task_failures);
    (results, crash_msgs)
}

/// Runs one worker slot's files. When the worker dies, the test it was running fails with the
/// worker's error and the files it had not finished go to a new worker, as in Playwright. A
/// worker that dies before its first test is blamed on the first file it had not loaded: that
/// file is reported as not run (it would kill the next worker too) and the others go on.
/// Returns every result and the message of each crash.
#[allow(clippy::too_many_arguments)]
async fn run_worker_slot(
    launcher: &JsLauncher,
    worker_script: &Path,
    cwd: &Path,
    mut job: WorkerJobPayload,
    machine_stdout: bool,
    next_worker_index: &AtomicUsize,
    stop: &RunStopState,
    live_list: Option<&LiveListReporter>,
    use_persistent_pool: bool,
    pooled_worker: &mut Option<PersistentWorker>,
) -> (Vec<TestResultEvent>, Vec<String>) {
    let mut results: Vec<TestResultEvent> = Vec::new();
    let mut crash_msgs: Vec<String> = Vec::new();
    let repeat_each_index = job.repeat_each_index;
    loop {
        if stop.is_stopped() {
            break;
        }
        job.max_failures = stop.max_failures;
        let mut run = if use_persistent_pool {
            run_on_persistent_worker(
                launcher,
                worker_script,
                &job,
                machine_stdout,
                stop,
                live_list,
                pooled_worker,
                &mut crash_msgs,
            )
            .await
        } else {
            match run_single_worker(launcher, worker_script, &job, machine_stdout, stop, live_list)
                .await
            {
                Ok(run) => run,
                Err(err) => WorkerRun {
                    crash: Some(format!("worker failed: {err}")),
                    ..WorkerRun::default()
                },
            }
        };
        run.flush_live_result(live_list);
        crash_msgs.append(&mut run.collection_errors);
        crash_msgs.extend(std::mem::take(&mut run.teardown_errors));
        if let Some(index) = run.last_worker_index {
            next_worker_index
                .fetch_max(index.saturating_add(job.worker_index_stride), Ordering::Relaxed);
            if let Some(ref mut w) = pooled_worker {
                w.worker_index = index;
            }
        }
        let made_progress = !run.results.is_empty() || run.in_flight.is_some() || !run.done_files.is_empty();
        job.exclude_tests.extend(run.results.iter().map(TestKey::of));
        results.extend(run.results);
        if let Some((timeout_ms, elapsed_ms)) = run.timed_out {
            let had_test = run.in_flight.is_some();
            if let Some(begun) = run.in_flight.take() {
                if stop.is_stopped() {
                    // Nobody is left to run the next attempt.
                    let mut res = begun.timed_out(timeout_ms, elapsed_ms);
                    res.repeat_each_index = repeat_each_index;
                    if let Some(ll) = live_list {
                        ll.on_result(&res);
                    }
                    job.exclude_tests.push(TestKey::of(&res));
                    results.push(res);
                } else {
                    // As in Playwright, a timed-out test is retried in a new worker: that worker
                    // goes on with the next attempt, and reports the failure itself when the
                    // test has no retry left. The failure counts when it is reported.
                    let res = begun.timed_out(timeout_ms, elapsed_ms);
                    // The attempt always moves on, whatever the worker reported: a worker killed
                    // in a hook before its first attempt armed has no retry of its own to give.
                    let same = |r: &ResumeAttempt| {
                        r.file == res.file && r.line == res.line && r.title_path == res.title_path
                    };
                    let attempt = job
                        .resume_attempts
                        .iter()
                        .filter(|r| same(r))
                        .map(|r| r.attempt + 1)
                        .max()
                        .unwrap_or(0)
                        .max(run.timed_out_retry + 1);
                    job.resume_attempts.retain(|r| !same(r));
                    job.resume_attempts.push(ResumeAttempt {
                        file: res.file.clone(),
                        line: res.line,
                        title_path: res.title_path.clone(),
                        attempt,
                        error_message: res.error_message.clone().unwrap_or_default(),
                        duration_ms: res.duration_ms,
                    });
                }
            }
            if had_test || stop.is_stopped() {
                job.spec_files.retain(|f| !run.done_files.contains(f));
                if job.spec_files.is_empty() || stop.is_stopped() {
                    break;
                }
                job.worker_index = next_worker_index.fetch_add(job.worker_index_stride, Ordering::Relaxed);
                continue;
            }
            // Killed with no test in flight: a hook (a file's last afterAll) blocked the event
            // loop. Respawning would run it again, so it goes the way of a worker crash.
            run.crash = Some(format!(
                "A beforeAll / afterAll hook blocked the test worker past its timeout of {timeout_ms}ms: worker killed."
            ));
        }
        if stop.is_stopped() {
            crash_msgs.extend(run.crash);
            // The test the worker was running when the run stopped is not lost: it is reported
            // as interrupted.
            if let Some(begun) = run.in_flight {
                let mut res = begun.interrupted();
                res.repeat_each_index = repeat_each_index;
                if let Some(ll) = live_list {
                    ll.on_result(&res);
                }
                results.push(res);
            }
            break;
        }
        let Some(crash) = run.crash else { break };
        if let Some(begun) = run.in_flight {
            let mut crashed = begun.crashed(&crash);
            crashed.repeat_each_index = repeat_each_index;
            if let Some(ll) = live_list {
                ll.on_result(&crashed);
            }
            job.exclude_tests.push(TestKey::of(&crashed));
            results.push(crashed);
            stop.record_failure();
        }
        job.spec_files.retain(|f| !run.done_files.contains(f));
        if !made_progress {
            let culprit = job.spec_files.iter().position(|f| !run.loaded_files.contains(f)).unwrap_or(0);
            if culprit < job.spec_files.len() {
                let file = job.spec_files.remove(culprit);
                let mut entry = TestResultEvent::file_entry(
                    cwd,
                    &file,
                    "not run: the test worker exited",
                    job.project_name.clone().unwrap_or_default(),
                    "failed",
                    crash.clone(),
                );
                entry.repeat_each_index = repeat_each_index;
                if let Some(ll) = live_list {
                    ll.on_result(&entry);
                }
                results.push(entry);
                stop.record_failure();
            }
        }
        crash_msgs.push(crash);
        if job.spec_files.is_empty() || stop.is_stopped() {
            break;
        }
        job.worker_index = next_worker_index.fetch_add(job.worker_index_stride, Ordering::Relaxed);
    }
    (results, crash_msgs)
}

/// What one worker process reported before it exited.
#[derive(Default)]
struct WorkerRun {
    pending_live_result: bool,
    collection_errors: Vec<String>,
    last_worker_index: Option<usize>,
    results: Vec<TestResultEvent>,
    /// The test that had begun and not finished.
    in_flight: Option<TestBegin>,
    /// Spec files (as given in the job) the worker had imported.
    loaded_files: Vec<String>,
    /// Spec files (as given in the job) the worker finished.
    done_files: Vec<String>,
    /// Why the worker exited abnormally.
    crash: Option<String>,
    /// Worker-scoped fixture teardown errors emitted before worker exit.
    teardown_errors: Vec<String>,
    /// Set when the runner killed the worker because a test stayed blocked past its timeout
    /// (`(timeout_ms, elapsed_ms)`).
    timed_out: Option<(u64, u64)>,
    /// The attempt (`testInfo.retry`) that was running when the watchdog struck.
    timed_out_retry: usize,
}

impl WorkerRun {
    // The last result is provisional while its suite is tearing down.
    fn flush_live_result(&mut self, reporter: Option<&LiveListReporter>) {
        if self.pending_live_result {
            if let (Some(list), Some(last)) = (reporter, self.results.last()) {
                list.on_result(last);
            }
            self.pending_live_result = false;
        }
    }
}

/// Grace above a test's JS timeout before the runner kills a wedged worker: gives a normal async
/// timeout time to fire in JS and emit `test_teardown`, while interrupting a synchronous loop.
/// Overridable via `PLAYRIGHT_SYNC_LOOP_WATCHDOG_GRACE_MS` (clamped 200..=60_000).
const SYNC_LOOP_WATCHDOG_GRACE_MS: u64 = 1_500;
/// Upper bound for the teardown of a test whose timeout already struck in JS, in case teardown
/// itself wedges. Overridable via `PLAYRIGHT_TEARDOWN_WATCHDOG_GRACE_MS` (clamped 200..=60_000).
const TEARDOWN_WATCHDOG_GRACE_MS: u64 = 15_000;
/// What the watchdog leaves, at least, for the harness's own work once a test body has ended.
/// Overridable via `PLAYRIGHT_POST_BODY_ALLOWANCE_MS` (clamped 200..=60_000).
const POST_BODY_ALLOWANCE_MS: u64 = 5_000;

fn parse_watchdog_ms(raw: Option<&str>, default_ms: u64) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .map(|v| v.clamp(200, 60_000))
        .unwrap_or(default_ms)
}

fn sync_loop_watchdog_grace_ms() -> u64 {
    parse_watchdog_ms(
        std::env::var("PLAYRIGHT_SYNC_LOOP_WATCHDOG_GRACE_MS")
            .ok()
            .as_deref(),
        SYNC_LOOP_WATCHDOG_GRACE_MS,
    )
}

fn teardown_watchdog_grace_ms() -> u64 {
    parse_watchdog_ms(
        std::env::var("PLAYRIGHT_TEARDOWN_WATCHDOG_GRACE_MS")
            .ok()
            .as_deref(),
        TEARDOWN_WATCHDOG_GRACE_MS,
    )
}

fn post_body_allowance_ms() -> u64 {
    parse_watchdog_ms(
        std::env::var("PLAYRIGHT_POST_BODY_ALLOWANCE_MS")
            .ok()
            .as_deref(),
        POST_BODY_ALLOWANCE_MS,
    )
}

#[derive(Deserialize)]
struct WorkerTestResultPayload {
    #[serde(default, rename = "awaitFailureDecision")]
    await_failure_decision: bool,
    #[serde(flatten)]
    result: TestResultEvent,
}

/// Single-pass typed worker stdout event replacing intermediate `serde_json::Value` decoding.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WorkerEvent {
    WorkerTeardown {
        #[serde(rename = "timeoutMs", default)]
        timeout_ms: u64,
    },
    WorkerIndex {
        #[serde(default)]
        index: usize,
    },
    CollectionError {
        #[serde(default)]
        message: String,
    },
    TestsNotRun {
        #[serde(default)]
        count: u64,
    },
    TestBegin(TestBegin),
    TestTimeout {
        #[serde(rename = "timeoutMs", default)]
        timeout_ms: u64,
        #[serde(rename = "resetClock", default)]
        reset_clock: bool,
        #[serde(default)]
        retry: Option<usize>,
    },
    TestTeardown {
        #[serde(rename = "timedOut", default)]
        timed_out: bool,
    },
    FileLoaded {
        file: String,
    },
    FileDone {
        file: String,
    },
    JobDone {
        #[serde(default)]
        ok: bool,
        #[serde(default, alias = "hadFailure")]
        had_failure: bool,
        #[serde(default)]
        error: Option<String>,
    },
    WorkerTeardownError {
        #[serde(default)]
        error: String,
    },
    TestResult(Box<WorkerTestResultPayload>),
}

type WorkerScopeKey = (Option<String>, Option<usize>, Option<String>, Option<String>);

fn worker_scope_key(job: &WorkerJobPayload) -> WorkerScopeKey {
    (
        job.config_path.clone(),
        job.project_index,
        job.project_name.clone(),
        job.matrix_cell.as_ref().map(|m| m.id.clone()),
    )
}

struct PersistentWorker {
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    lines: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    stderr_buf: Arc<Mutex<String>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    scope_key: WorkerScopeKey,
    worker_index: usize,
    // Dropped AFTER `child` is killed/reaped so the PID cannot be reused while still tracked.
    untrack: Option<(UntrackOnDrop, playright_daemon::top::Worker)>,
}

impl PersistentWorker {
    fn spawn(
        launcher: &JsLauncher,
        worker_script: &Path,
        scope_key: WorkerScopeKey,
        worker_index: usize,
    ) -> anyhow::Result<Self> {
        let mut cmd = launcher.command();
        cmd.env("PLAYRIGHT_WORKER_PERSISTENT", "1");
        cmd.arg(worker_script);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd.kill_on_drop(true);
        let mut child = cmd.spawn()?;
        let worker_pid = child.id().map(|p| p as i32);
        let untrack = worker_pid.map(|pid| {
            crate::reaper::track(crate::reaper::Target::Process(pid));
            (
                UntrackOnDrop(crate::reaper::Target::Process(pid)),
                launcher.monitor.worker(pid as u32),
            )
        });
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let stderr_buf_clone = Arc::clone(&stderr_buf);
        let stderr_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                if line.starts_with("[playright] ") {
                    use std::io::Write;
                    let mut err = std::io::stderr();
                    let _ = writeln!(err, "{line}").and_then(|()| err.flush());
                }
                if let Ok(mut guard) = stderr_buf_clone.lock() {
                    guard.push_str(&line);
                    guard.push('\n');
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            lines: BufReader::new(stdout).lines(),
            stderr_buf,
            stderr_task: Some(stderr_task),
            scope_key,
            worker_index,
            untrack,
        })
    }

    async fn kill_and_reap(mut self) -> String {
        drop(self.stdin.take());
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        drop(self.untrack.take());
        if let Some(task) = self.stderr_task.take() {
            let _ = tokio::time::timeout(Duration::from_millis(500), task).await;
        }
        self.stderr_buf
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    async fn shutdown(mut self, machine_stdout: bool) -> Option<String> {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"{\"type\":\"shutdown\"}\n").await;
            let _ = stdin.flush().await;
            drop(stdin);
        }
        let grace_ms = teardown_watchdog_grace_ms();
        let sync_loop_grace_ms = sync_loop_watchdog_grace_ms();
        let mut deadline = tokio::time::Instant::now() + Duration::from_millis(grace_ms);
        let mut tearing_down_worker = false;
        let mut active_timeout_ms: u64 = grace_ms;
        let mut teardown_errors: Vec<String> = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, self.lines.next_line()).await {
                Ok(Ok(Some(line))) => {
                    if let Some((prefix, json_str)) = line.split_once("__PR_EVENT__:") {
                        if !prefix.is_empty() {
                            forward_line(machine_stdout, prefix);
                        }
                        match serde_json::from_str::<WorkerEvent>(json_str) {
                            Ok(WorkerEvent::WorkerTeardown { timeout_ms }) => {
                                tearing_down_worker = timeout_ms > 0;
                                if timeout_ms > 0 {
                                    active_timeout_ms = timeout_ms;
                                    deadline = tokio::time::Instant::now()
                                        + Duration::from_millis(
                                            timeout_ms.saturating_add(sync_loop_grace_ms),
                                        );
                                }
                            }
                            Ok(WorkerEvent::WorkerTeardownError { error }) => {
                                let msg = if error.trim().is_empty() {
                                    "worker fixture teardown failed".to_string()
                                } else {
                                    error
                                };
                                teardown_errors.push(msg);
                            }
                            Ok(WorkerEvent::TestsNotRun { count }) if count > 0 => {
                                eprintln!("{count} did not run");
                            }
                            _ => {}
                        }
                    } else {
                        forward_line(machine_stdout, &line);
                    }
                }
                Ok(Ok(None)) | Ok(Err(_)) | Err(_) => break,
            }
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let exited = tokio::time::timeout(remaining, self.child.wait()).await;
        let exit_err = match exited {
            Ok(Ok(status)) if status.success() => {
                if tearing_down_worker {
                    Some(format!(
                        "Error: worker process exited unexpectedly ({status}) during teardown"
                    ))
                } else {
                    None
                }
            }
            Ok(Ok(status)) => Some(format!("worker exited abnormally during teardown ({status})")),
            Ok(Err(e)) => Some(format!("failed waiting for worker teardown: {e}")),
            Err(_) => {
                let _ = self.child.kill().await;
                let _ = self.child.wait().await;
                if tearing_down_worker {
                    Some(format!(
                        "Worker fixture teardown timeout of {active_timeout_ms}ms exceeded."
                    ))
                } else {
                    Some(format!(
                        "worker teardown timed out after {grace_ms}ms: worker killed"
                    ))
                }
            }
        };
        drop(self.untrack.take());
        if let Some(task) = self.stderr_task.take() {
            let _ = tokio::time::timeout(Duration::from_millis(500), task).await;
        }
        if !teardown_errors.is_empty() {
            return Some(format!(
                "worker fixture teardown error: {}",
                teardown_errors.join("; ")
            ));
        }
        if let Some(err) = exit_err {
            let stderr = self
                .stderr_buf
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            return Some(if stderr.trim().is_empty() {
                err
            } else {
                format!("{err}:\n{stderr}")
            });
        }
        None
    }
}

fn should_recycle_persistent_worker(
    job: &WorkerJobPayload,
    run: &WorkerRun,
    ok: bool,
    had_failure: bool,
    stopped: bool,
) -> bool {
    if stopped
        || !ok
        || had_failure
        || run.timed_out.is_some()
        || run.crash.is_some()
        || !run.collection_errors.is_empty()
        || !run.teardown_errors.is_empty()
    {
        return true;
    }
    if job.repeat_each_index > 0 || !job.resume_attempts.is_empty() {
        return true;
    }
    run.results
        .iter()
        .any(|r| r.status != "passed" && r.status != "skipped")
}

enum EventStep {
    Continue,
    StopEarly,
    AwaitFailureDecision,
    JobDone {
        ok: bool,
        had_failure: bool,
        error: Option<String>,
    },
    WorkerTeardownError(String),
}

#[allow(clippy::too_many_arguments)]
fn apply_worker_event(
    event: WorkerEvent,
    job: &WorkerJobPayload,
    run: &mut WorkerRun,
    test_started: &mut Option<tokio::time::Instant>,
    active_timeout_ms: &mut u64,
    current_retry: &mut usize,
    watchdog_deadline: &mut Option<tokio::time::Instant>,
    tearing_down_worker: &mut bool,
    stop: &RunStopState,
    live_list: Option<&LiveListReporter>,
    sync_loop_grace_ms: u64,
    teardown_grace_ms: u64,
    post_body_ms: u64,
) -> EventStep {
    match event {
        WorkerEvent::WorkerTeardown { timeout_ms } => {
            *active_timeout_ms = timeout_ms;
            *tearing_down_worker = timeout_ms > 0;
            let now = tokio::time::Instant::now();
            *test_started = Some(now);
            *watchdog_deadline = (*tearing_down_worker).then(|| {
                now + std::time::Duration::from_millis(
                    timeout_ms.saturating_add(sync_loop_grace_ms),
                )
            });
            EventStep::Continue
        }
        WorkerEvent::WorkerIndex { index } => {
            run.last_worker_index = Some(run.last_worker_index.unwrap_or(0).max(index));
            EventStep::Continue
        }
        WorkerEvent::CollectionError { message } => {
            if !message.is_empty() {
                run.collection_errors.push(message);
            }
            EventStep::Continue
        }
        WorkerEvent::TestsNotRun { count } => {
            if count > 0 {
                eprintln!("{count} did not run");
            }
            EventStep::Continue
        }
        WorkerEvent::TestBegin(begin) => {
            run.flush_live_result(live_list);
            *active_timeout_ms = begin.timeout_ms.unwrap_or(0);
            run.in_flight = Some(begin);
            *test_started = Some(tokio::time::Instant::now());
            *current_retry = 0;
            // Not armed yet: the worker arms it (`test_timeout`) when a hook or an attempt starts.
            *watchdog_deadline = None;
            EventStep::Continue
        }
        WorkerEvent::TestTimeout {
            timeout_ms,
            reset_clock,
            retry,
        } => {
            *active_timeout_ms = timeout_ms;
            if reset_clock {
                *test_started = Some(tokio::time::Instant::now());
                if let Some(r) = retry {
                    *current_retry = r;
                }
            }
            let origin = test_started.unwrap_or_else(tokio::time::Instant::now);
            *watchdog_deadline = if timeout_ms > 0 {
                Some(
                    origin
                        + std::time::Duration::from_millis(
                            timeout_ms.saturating_add(sync_loop_grace_ms),
                        ),
                )
            } else {
                None
            };
            EventStep::Continue
        }
        WorkerEvent::TestTeardown { timed_out } => {
            let now = tokio::time::Instant::now();
            if timed_out {
                if *active_timeout_ms > 0 {
                    *watchdog_deadline = Some(now + std::time::Duration::from_millis(teardown_grace_ms));
                }
            } else if let Some(deadline) = *watchdog_deadline {
                let allowance = now + std::time::Duration::from_millis(post_body_ms);
                *watchdog_deadline = Some(deadline.max(allowance));
            }
            EventStep::Continue
        }
        WorkerEvent::FileLoaded { file } => {
            run.loaded_files.push(file);
            EventStep::Continue
        }
        WorkerEvent::FileDone { file } => {
            run.flush_live_result(live_list);
            run.done_files.push(file);
            EventStep::Continue
        }
        WorkerEvent::JobDone {
            ok,
            had_failure,
            error,
        } => {
            run.flush_live_result(live_list);
            EventStep::JobDone {
                ok,
                had_failure,
                error,
            }
        }
        WorkerEvent::WorkerTeardownError { error } => {
            let msg = if error.trim().is_empty() {
                "worker fixture teardown failed".to_string()
            } else {
                format!("worker fixture teardown error: {error}")
            };
            EventStep::WorkerTeardownError(msg)
        }
        WorkerEvent::TestResult(boxed_payload) => {
            let WorkerTestResultPayload {
                await_failure_decision,
                result: mut ev,
            } = *boxed_payload;
            let needs_reply = job.max_failures.is_some() && await_failure_decision;
            run.in_flight = None;
            *test_started = None;
            *active_timeout_ms = 0;
            *watchdog_deadline = None;
            ev.repeat_each_index = job.repeat_each_index;
            if ev.diagnosis.is_none() {
                ev.diagnosis = crate::flake_diagnosis::diagnose(&ev);
            }
            run.flush_live_result(live_list);
            run.pending_live_result = live_list.is_some();
            let failed = ev.status == "failed" && !stop.is_quarantined(&ev);
            run.results.push(ev);
            if failed {
                stop.record_failure();
            }
            if needs_reply {
                return EventStep::AwaitFailureDecision;
            }
            if failed && stop.is_stopped() {
                return EventStep::StopEarly;
            }
            EventStep::Continue
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_on_persistent_worker(
    launcher: &JsLauncher,
    worker_script: &Path,
    job: &WorkerJobPayload,
    machine_stdout: bool,
    stop: &RunStopState,
    live_list: Option<&LiveListReporter>,
    pooled_worker: &mut Option<PersistentWorker>,
    shutdown_errors: &mut Vec<String>,
) -> WorkerRun {
    let scope_key = worker_scope_key(job);
    if let Some(existing) = pooled_worker.as_ref() {
        if existing.scope_key != scope_key
            || job.repeat_each_index > 0
            || !job.resume_attempts.is_empty()
        {
            if let Some(old) = pooled_worker.take() {
                if let Some(err) = old.shutdown(machine_stdout).await {
                    shutdown_errors.push(err);
                }
            }
        }
    }
    let mut worker = match pooled_worker.take() {
        Some(w) => w,
        None => match PersistentWorker::spawn(launcher, worker_script, scope_key, job.worker_index) {
            Ok(w) => w,
            Err(err) => {
                return WorkerRun {
                    crash: Some(format!("worker failed: {err}")),
                    ..WorkerRun::default()
                };
            }
        },
    };

    if let Ok(mut guard) = worker.stderr_buf.lock() {
        guard.clear();
    }

    let payload_line = match serde_json::to_string(&serde_json::json!({
        "type": "run",
        "job": job,
    })) {
        Ok(s) => s,
        Err(err) => {
            worker.kill_and_reap().await;
            return WorkerRun {
                crash: Some(format!("failed to serialize worker job: {err}")),
                ..WorkerRun::default()
            };
        }
    };

    let write_res = async {
        let stdin = worker
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("worker stdin closed"))?;
        stdin.write_all(payload_line.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    if let Err(err) = write_res {
        let err_out = worker.kill_and_reap().await;
        return WorkerRun {
            crash: Some(if err_out.trim().is_empty() {
                format!("persistent worker write failed: {err}")
            } else {
                format!("persistent worker failed ({err}):\n{err_out}")
            }),
            ..WorkerRun::default()
        };
    }

    let sync_loop_grace_ms = sync_loop_watchdog_grace_ms();
    let teardown_grace_ms = teardown_watchdog_grace_ms();
    let post_body_ms = post_body_allowance_ms();
    let mut run = WorkerRun::default();
    let mut test_started: Option<tokio::time::Instant> = None;
    let mut active_timeout_ms: u64 = 0;
    let mut current_retry: usize = 0;
    let mut watchdog_deadline: Option<tokio::time::Instant> = None;
    let mut tearing_down_worker = false;

    loop {
        let notified = stop.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if stop.is_stopped() {
            worker.kill_and_reap().await;
            return run;
        }
        let next_line = tokio::select! {
            biased;
            _ = notified => {
                worker.kill_and_reap().await;
                return run;
            }
            _ = async {
                if let Some(deadline) = stop.global_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                stop.trigger_global_timeout();
                worker.kill_and_reap().await;
                return run;
            }
            _ = async {
                if let Some(deadline) = watchdog_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                let elapsed_ms = test_started
                    .map(|t| t.elapsed().as_millis() as u64)
                    .unwrap_or(active_timeout_ms);
                worker.kill_and_reap().await;
                if tearing_down_worker {
                    run.crash = Some(format!(
                        "Worker fixture teardown timeout of {active_timeout_ms}ms exceeded."
                    ));
                    return run;
                }
                run.timed_out = Some((active_timeout_ms, elapsed_ms));
                run.timed_out_retry = current_retry;
                return run;
            }
            res = worker.lines.next_line() => res,
        };
        let Ok(Some(line)) = next_line else {
            // Worker closed stdout unexpectedly before emitting `job_done`.
            // Drop stdin immediately and bound `child.wait()` so a hung child cannot stall the runner.
            drop(worker.stdin.take());
            let (exit_status, status_desc) =
                match tokio::time::timeout(Duration::from_secs(2), worker.child.wait()).await {
                    Ok(Ok(s)) => (Some(s), s.to_string()),
                    Ok(Err(e)) => (None, e.to_string()),
                    Err(_) => {
                        let _ = worker.child.kill().await;
                        match worker.child.wait().await {
                            Ok(s) => (None, format!("{s} (killed after stdout EOF hang)")),
                            Err(e) => (None, format!("{e} (killed after stdout EOF hang)")),
                        }
                    }
                };
            drop(worker.untrack.take());
            if let Some(task) = worker.stderr_task.take() {
                let _ = tokio::time::timeout(Duration::from_millis(500), task).await;
            }
            // process.exit(0) can bypass teardown. Missing `job_done` / `file_done`, not just
            // the OS status, establishes that the worker did not finish its files cleanly.
            if exit_status.is_some_and(|s| s.success()) {
                let message = format!(
                    "Error: worker process exited unexpectedly ({status_desc}) before completing its files"
                );
                if run.in_flight.is_none() {
                    if let Some(last) = run.results.last_mut() {
                        if !run.done_files.contains(&last.file) && last.status != "failed" {
                            last.status = "failed".into();
                            last.error_message = Some(message.clone());
                            last.diagnosis = crate::flake_diagnosis::diagnose(last);
                            if !stop.is_quarantined(last) {
                                stop.record_failure();
                            }
                        }
                    }
                }
                run.crash = Some(message);
                return run;
            }
            let err_out = worker
                .stderr_buf
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            run.crash = Some(if err_out.trim().is_empty() {
                format!("test worker exited abnormally ({status_desc})")
            } else {
                format!("test worker failed ({status_desc}):\n{err_out}")
            });
            return run;
        };
        if let Some((prefix, json_str)) = line.split_once("__PR_EVENT__:") {
            if !prefix.is_empty() {
                forward_line(machine_stdout, prefix);
            }
            let Ok(event) = serde_json::from_str::<WorkerEvent>(json_str) else {
                continue;
            };
            match apply_worker_event(
                event,
                job,
                &mut run,
                &mut test_started,
                &mut active_timeout_ms,
                &mut current_retry,
                &mut watchdog_deadline,
                &mut tearing_down_worker,
                stop,
                live_list,
                sync_loop_grace_ms,
                teardown_grace_ms,
                post_body_ms,
            ) {
                EventStep::Continue => {}
                EventStep::WorkerTeardownError(err) => {
                    shutdown_errors.push(err);
                }
                EventStep::StopEarly | EventStep::AwaitFailureDecision => {
                    worker.kill_and_reap().await;
                    return run;
                }
                EventStep::JobDone {
                    ok,
                    had_failure,
                    error,
                } => {
                    if !should_recycle_persistent_worker(
                        job,
                        &run,
                        ok,
                        had_failure,
                        stop.is_stopped(),
                    ) {
                        *pooled_worker = Some(worker);
                    } else if ok && !stop.is_stopped() {
                        // Recycle cleanly on test failure, retry, or repeat so worker-scoped
                        // fixture teardown runs and any teardown error is captured.
                        if let Some(err) = worker.shutdown(machine_stdout).await {
                            shutdown_errors.push(err);
                        }
                    } else {
                        let err_out = worker.kill_and_reap().await;
                        if !ok {
                            run.crash = Some(match error {
                                Some(msg) if !msg.is_empty() => msg,
                                _ if !err_out.trim().is_empty() => {
                                    format!("test worker failed:\n{err_out}")
                                }
                                _ => "test worker reported job failure".to_string(),
                            });
                        }
                    }
                    return run;
                }
            }
        } else {
            forward_line(machine_stdout, &line);
        }
    }
}

async fn run_single_worker(
    launcher: &JsLauncher,
    worker_script: &Path,
    job: &WorkerJobPayload,
    machine_stdout: bool,
    stop: &RunStopState,
    live_list: Option<&LiveListReporter>,
) -> anyhow::Result<WorkerRun> {
    let mut cmd = launcher.command();
    cmd.env("PLAYRIGHT_WORKER_JOB", serde_json::to_string(job)?);
    cmd.arg(worker_script);
    if job.max_failures.is_some() {
        cmd.stdin(Stdio::piped());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    // A panic on the way (a closed stdout) must not leave the worker running.
    cmd.kill_on_drop(true);
    let mut child = cmd.spawn()?;
    let worker_pid = child.id().map(|p| p as i32);
    // Unregisters on every early way out of this function. Declared after `child`, so it drops
    // first, while the worker is not yet reaped and its pid cannot be reused.
    let mut untrack_worker = worker_pid.map(|pid| {
        crate::reaper::track(crate::reaper::Target::Process(pid));
        (UntrackOnDrop(crate::reaper::Target::Process(pid)), launcher.monitor.worker(pid as u32))
    });
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();

    let stderr_task = tokio::spawn(async move {
        let mut buf = String::new();
        let mut reader = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = reader.next_line().await {
            if line.starts_with("[playright] ") {
                use std::io::Write;
                let mut err = std::io::stderr();
                let _ = writeln!(err, "{line}").and_then(|()| err.flush());
            }
            buf.push_str(&line);
            buf.push('\n');
        }
        buf
    });

    let sync_loop_grace_ms = sync_loop_watchdog_grace_ms();
    let teardown_grace_ms = teardown_watchdog_grace_ms();
    let post_body_ms = post_body_allowance_ms();
    let mut run = WorkerRun::default();
    let mut lines = BufReader::new(stdout).lines();
    let mut test_started: Option<tokio::time::Instant> = None;
    let mut active_timeout_ms: u64 = 0;
    let mut current_retry: usize = 0;
    let mut watchdog_deadline: Option<tokio::time::Instant> = None;
    let mut stopped_early = false;
    let mut tearing_down_worker = false;
    let mut finishing_at_limit = false;

    loop {
        let notified = stop.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !finishing_at_limit && stop.is_stopped() {
            stopped_early = true;
            break;
        }
        let next_line = tokio::select! {
            biased;
            _ = notified, if !finishing_at_limit => {
                stopped_early = true;
                break;
            }
            _ = async {
                if let Some(deadline) = stop.global_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                stop.trigger_global_timeout();
                stopped_early = true;
                break;
            }
            _ = async {
                if let Some(deadline) = watchdog_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                // The worker stayed silent past the test timeout (e.g. a synchronous infinite loop).
                let elapsed_ms = test_started
                    .map(|t| t.elapsed().as_millis() as u64)
                    .unwrap_or(active_timeout_ms);
                let _ = child.kill().await;
                let _ = child.wait().await;
                drop(untrack_worker.take());
                let _ = stderr_task.await;
                if tearing_down_worker || finishing_at_limit {
                    run.crash = Some(format!("Worker fixture teardown timeout of {active_timeout_ms}ms exceeded."));
                    return Ok(run);
                }
                run.timed_out = Some((active_timeout_ms, elapsed_ms));
                run.timed_out_retry = current_retry;
                return Ok(run);
            }
            res = lines.next_line() => res,
        };
        let Ok(Some(line)) = next_line else { break };
        if let Some((prefix, json_str)) = line.split_once("__PR_EVENT__:") {
            if !prefix.is_empty() {
                forward_line(machine_stdout, prefix);
            }
            let Ok(event) = serde_json::from_str::<WorkerEvent>(json_str) else {
                continue;
            };
            match apply_worker_event(
                event,
                job,
                &mut run,
                &mut test_started,
                &mut active_timeout_ms,
                &mut current_retry,
                &mut watchdog_deadline,
                &mut tearing_down_worker,
                stop,
                live_list,
                sync_loop_grace_ms,
                teardown_grace_ms,
                post_body_ms,
            ) {
                EventStep::Continue | EventStep::JobDone { .. } => {}
                EventStep::WorkerTeardownError(err) => {
                    run.teardown_errors.push(err);
                }
                EventStep::StopEarly => {
                    stopped_early = true;
                    break;
                }
                EventStep::AwaitFailureDecision => {
                    // Let the worker that trips the limit run fixture teardown.
                    // Other slots still stop immediately via the notification.
                    finishing_at_limit = stop.is_stopped();
                    if let Some(stdin) = child.stdin.as_mut() {
                        if let Err(err) = stdin.write_all(&[u8::from(finishing_at_limit)]).await {
                            // Keep results already received if the worker died during the handshake.
                            run.crash = Some(format!(
                                "worker failure decision could not be sent: {err}"
                            ));
                            stopped_early = true;
                            break;
                        }
                    }
                    if finishing_at_limit {
                        active_timeout_ms = job.timeout_ms.filter(|&ms| ms > 0).unwrap_or(30_000);
                        watchdog_deadline = Some(
                            tokio::time::Instant::now()
                                + std::time::Duration::from_millis(active_timeout_ms),
                        );
                    }
                }
            }
        } else {
            forward_line(machine_stdout, &line);
        }
    }

    if stopped_early {
        let _ = child.kill().await;
        let _ = child.wait().await;
        drop(untrack_worker.take());
        let _ = stderr_task.await;
        return Ok(run);
    }

    let status = child.wait().await;
    // Reaped: its pid may be reused from now on, so the reaper must forget it now, once.
    drop(untrack_worker.take());
    let status = status?;
    let err_out = stderr_task.await.unwrap_or_default();
    // process.exit(0) can bypass teardown. The completion event, not just
    // the OS status, establishes that the worker finished the whole file.
    if status.success() && (tearing_down_worker || (!finishing_at_limit && run.done_files.len() < job.spec_files.len())) {
        let message = format!("Error: worker process exited unexpectedly ({status}) before completing its files");
        if run.in_flight.is_none() {
            // A final afterAll runs after the test result but before file_done.
            // Correct that result in place so recovery will not rerun the test.
            if let Some(last) = run.results.last_mut() {
                if !run.done_files.contains(&last.file) && last.status != "failed" {
                    last.status = "failed".into();
                    last.error_message = Some(message.clone());
                    last.diagnosis = crate::flake_diagnosis::diagnose(last);
                    if !stop.is_quarantined(last) {
                        stop.record_failure();
                    }
                }
            }
        }
        run.crash = Some(message);
    } else if !status.success() {
        run.crash = Some(if err_out.trim().is_empty() {
            format!("test worker exited abnormally ({status})")
        } else {
            format!("test worker failed ({status}):\n{err_out}")
        });
    }
    Ok(run)
}

fn is_inside_node_modules(pkg_dir: &Path) -> bool {
    pkg_dir.components().any(|c| c.as_os_str() == "node_modules")
}

fn resolve_worker_entrypoint(pkg_dir: &Path, is_bun: bool) -> PathBuf {
    let dist_worker = pkg_dir.join("dist").join("worker.js");
    let src_worker = pkg_dir.join("src").join("worker.ts");
    // Node.js rejects TS stripping under node_modules (ERR_UNSUPPORTED_NODE_MODULES_TYPE_STRIPPING)
    // and older Node LTS versions do not support unflagged `.ts` execution.
    if (!is_bun || is_inside_node_modules(pkg_dir)) && dist_worker.exists() {
        return dist_worker;
    }
    if src_worker.exists() {
        src_worker
    } else {
        dist_worker
    }
}

fn resolve_index_entrypoint(pkg_dir: &Path, is_bun: bool) -> PathBuf {
    let dist_index = pkg_dir.join("dist").join("index.js");
    let src_index = pkg_dir.join("src").join("index.ts");
    if (!is_bun || is_inside_node_modules(pkg_dir)) && dist_index.exists() {
        return dist_index;
    }
    if pkg_dir.join("src").join("worker.ts").exists() && src_index.exists() {
        return src_index;
    }
    if dist_index.exists() {
        return dist_index;
    }
    src_index
}

fn resolve_reporter_entrypoint(pkg_dir: &Path, is_bun: bool) -> PathBuf {
    let dist_reporter = pkg_dir.join("dist").join("reporter.js");
    let src_reporter = pkg_dir.join("src").join("reporterTypes.ts");
    let root_reporter = pkg_dir.join("reporter.js");
    if (!is_bun || is_inside_node_modules(pkg_dir)) && dist_reporter.exists() {
        return dist_reporter;
    }
    if pkg_dir.join("src").join("worker.ts").exists() && src_reporter.exists() {
        return src_reporter;
    }
    if dist_reporter.exists() {
        return dist_reporter;
    }
    if root_reporter.exists() {
        return root_reporter;
    }
    dist_reporter
}

pub(crate) fn resolve_test_package_dir(cwd: &Path, paths: &RuntimePaths) -> anyhow::Result<PathBuf> {
    if let Ok(env_dir) = std::env::var("PLAYRIGHT_TEST_PKG_DIR") {
        let p = PathBuf::from(&env_dir);
        if p.join("package.json").exists() {
            return Ok(p);
        }
    }

    for sub in [
        Path::new("@crewkit").join("playright"),
        Path::new("@playright").join("test"),
    ] {
        for anc in cwd.ancestors() {
            let cand = anc.join("node_modules").join(&sub);
            if cand.join("package.json").exists() {
                return Ok(cand.canonicalize().unwrap_or(cand));
            }
        }
    }

    // Prefer workspace/binary-adjacent packages over stale global ~/.playright/sdk/test during local development
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors() {
            let cand = anc.join("packages").join("test");
            if cand.join("package.json").exists() {
                return Ok(cand.canonicalize().unwrap_or(cand));
            }
            let share_sdk = anc.join("share").join("playright").join("sdk").join("test");
            if share_sdk.join("package.json").exists() {
                return Ok(share_sdk.canonicalize().unwrap_or(share_sdk));
            }
        }
    }

    let runtime_sdk = paths.runtime_dir.join("sdk").join("test");
    if runtime_sdk.join("package.json").exists() {
        return Ok(runtime_sdk.canonicalize().unwrap_or(runtime_sdk));
    }

    let compile_time = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test"));
    if compile_time.join("package.json").exists() {
        return Ok(compile_time.canonicalize().unwrap_or(compile_time));
    }

    for anc in cwd.ancestors() {
        let cand = anc.join("packages").join("test");
        if cand.join("package.json").exists() {
            return Ok(cand.canonicalize().unwrap_or(cand));
        }
    }

    anyhow::bail!("could not locate @crewkit/playright package; run install.sh or set PLAYRIGHT_TEST_PKG_DIR")
}

fn ensure_symlink_alias(link_path: &Path, pkg_dir: &Path) -> anyhow::Result<bool> {
    if link_path.exists() && std::fs::read_link(link_path).is_err() {
        // Real installed package already present; keep untouched
        return Ok(false);
    }
    if let (Ok(cur_canon), Ok(target_canon)) = (link_path.canonicalize(), pkg_dir.canonicalize()) {
        if cur_canon == target_canon {
            // Preserve valid relative symlinks (e.g. pnpm virtual store links).
            return Ok(false);
        }
    }
    let Some(parent) = link_path.parent() else {
        anyhow::bail!("symlink path has no parent directory: {}", link_path.display());
    };
    std::fs::create_dir_all(parent).with_context(|| {
        format!("failed to create symlink parent directory {}", parent.display())
    })?;
    let needs_link = match std::fs::read_link(link_path) {
        Ok(cur) => cur != pkg_dir,
        Err(_) => true,
    };
    if !needs_link {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        static SYMLINK_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SYMLINK_SEQ.fetch_add(1, Ordering::Relaxed);
        let base = link_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("link");
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let tmp_link = parent.join(format!(".{base}.{}.{nonce}.{seq}.tmp", std::process::id()));
        std::os::unix::fs::symlink(pkg_dir, &tmp_link).with_context(|| {
            format!(
                "failed to create temporary SDK symlink {} -> {}",
                tmp_link.display(),
                pkg_dir.display()
            )
        })?;
        // Atomic rename creates or replaces a symlink without an EEXIST or missing-link window
        // when concurrent runs share a fresh runtime directory (#185).
        if let Err(err) = std::fs::rename(&tmp_link, link_path) {
            let _ = std::fs::remove_file(&tmp_link);
            if link_path.exists() && std::fs::read_link(link_path).is_err() {
                return Ok(false);
            }
            if let (Ok(cur_canon), Ok(target_canon)) =
                (link_path.canonicalize(), pkg_dir.canonicalize())
            {
                if cur_canon == target_canon {
                    return Ok(false);
                }
            }
            return Err(err).with_context(|| {
                format!(
                    "failed to install SDK symlink {} -> {}",
                    link_path.display(),
                    pkg_dir.display()
                )
            });
        }
        Ok(true)
    }
    #[cfg(not(unix))]
    {
        Ok(false)
    }
}

pub(crate) fn ensure_project_sdk_symlink(
    project_dir: &Path,
    pkg_dir: &Path,
) -> anyhow::Result<Option<PathBuf>> {
    let primary_link = project_dir.join("node_modules").join("@crewkit").join("playright");
    // No `@playright/test` alias inside a project: npm sees it as an extraneous package
    // declaring the same `playright` bin, and its next install prunes both the alias and
    // `node_modules/.bin/playright`. Legacy imports resolve through the runner's loader hook.
    remove_stale_legacy_alias(&project_dir.join("node_modules"), pkg_dir);
    let created_primary = ensure_symlink_alias(&primary_link, pkg_dir)?;
    if created_primary {
        Ok(Some(primary_link))
    } else {
        Ok(None)
    }
}

/// Removes the `node_modules/@playright/test` alias earlier versions created in a project, and
/// nothing else: only a symlink with the absolute target those versions wrote, resolving to the
/// SDK, in a project whose `package.json` does not declare `@playright/test`. Package managers
/// write relative links (pnpm, `file:` dependencies) or real directories; those stay.
pub(crate) fn remove_stale_legacy_alias(node_modules: &Path, pkg_dir: &Path) {
    let scope = node_modules.join("@playright");
    let legacy = scope.join("test");
    let Ok(target) = std::fs::read_link(&legacy) else {
        return;
    };
    if !target.is_absolute() {
        return;
    }
    let ours = matches!(
        (legacy.canonicalize(), pkg_dir.canonicalize()),
        (Ok(cur), Ok(pkg)) if cur == pkg
    );
    if !ours {
        return;
    }
    if let Some(project) = node_modules.parent() {
        if let Ok(raw) = std::fs::read_to_string(project.join("package.json")) {
            if let Ok(manifest) = serde_json::from_str::<serde_json::Value>(&raw) {
                let declared = [
                    "dependencies",
                    "devDependencies",
                    "optionalDependencies",
                    "peerDependencies",
                ]
                .iter()
                .any(|k| manifest[*k].get("@playright/test").is_some());
                if declared {
                    return;
                }
            }
        }
    }
    let _ = std::fs::remove_file(&legacy);
    // Only drops the scope directory when it is now empty.
    let _ = std::fs::remove_dir(&scope);
}

fn bun_preload_path(node_modules_root: &Path) -> Option<PathBuf> {
    let p = node_modules_root.parent()?.join("bun-preload.mjs");
    p.is_file().then_some(p)
}

fn ensure_runtime_symlink(paths: &RuntimePaths, pkg_dir: &Path) -> anyhow::Result<PathBuf> {
    let nm_root = paths.runtime_dir.join("node_modules");
    let primary_link = nm_root.join("@crewkit").join("playright");
    let legacy_link = nm_root.join("@playright").join("test");
    let pw_compat_link = nm_root.join("@playwright").join("test");
    let pw_bare_link = nm_root.join("playwright");
    let pw_core_link = nm_root.join("playwright-core");
    let _ = ensure_symlink_alias(&primary_link, pkg_dir)?;
    let _ = ensure_symlink_alias(&legacy_link, pkg_dir)?;
    let _ = ensure_symlink_alias(&pw_compat_link, pkg_dir)?;
    let _ = ensure_symlink_alias(&pw_bare_link, pkg_dir)?;
    let _ = ensure_symlink_alias(&pw_core_link, pkg_dir)?;
    // Write a Bun `--preload` plugin so `@playwright/test`, `playwright`, `playwright/test`,
    // `playwright-core`, `@playwright/test/reporter`, `@playright/test`, and `@crewkit/playright`
    // resolve to PlayRight's SDK BEFORE any local `node_modules/@playwright/test` installed in the repo.
    let bun_index = resolve_index_entrypoint(pkg_dir, true);
    let bun_reporter = resolve_reporter_entrypoint(pkg_dir, true);
    let target_json = serde_json::to_string(&bun_index.to_string_lossy().as_ref())?;
    let reporter_target_json = serde_json::to_string(&bun_reporter.to_string_lossy().as_ref())?;
    let preload_src = format!(
        "import {{ plugin }} from 'bun';\n\
         import {{ createRequire }} from 'node:module';\n\
         const TARGET = {target_json};\n\
         const REPORTER_TARGET = {reporter_target_json};\n\
         const sdkMod = await import(TARGET);\n\
         const sdkExports = {{ ...sdkMod, default: sdkMod.default ?? sdkMod }};\n\
         let reporterExports = {{ default: {{}} }};\n\
         try {{\n\
           const repMod = await import(REPORTER_TARGET);\n\
           reporterExports = {{ ...repMod, default: repMod.default ?? repMod }};\n\
         }} catch {{}}\n\
         const SPECS = [\n\
           '@crewkit/playright',\n\
           '@crewkit/playright/test',\n\
           '@playright/test',\n\
           '@playright/test/test',\n\
           '@playwright/test',\n\
           '@playwright/test/test',\n\
           'playwright',\n\
           'playwright/test',\n\
           'playwright-core',\n\
         ];\n\
         const REPORTER_SPECS = [\n\
           '@crewkit/playright/reporter',\n\
           '@playright/test/reporter',\n\
           '@playwright/test/reporter',\n\
           'playwright/reporter',\n\
         ];\n\
         plugin({{\n\
           name: 'playright-sdk-alias',\n\
           setup(build) {{\n\
             for (const spec of SPECS) {{\n\
               build.module(spec, () => ({{ exports: sdkExports, loader: 'object' }}));\n\
             }}\n\
             for (const spec of REPORTER_SPECS) {{\n\
               build.module(spec, () => ({{ exports: reporterExports, loader: 'object' }}));\n\
             }}\n\
           }},\n\
         }});\n\
         // Prime CJS module cache for every virtual specifier before any user ESM import runs.\n\
         // Without this, Bun throws `TypeError: Requested module is already fetched.` when a\n\
         // worker loads an ESM spec and later a CJS spec requiring the same virtual specifier.\n\
         const primeRequire = createRequire(import.meta.url);\n\
         for (const spec of [...SPECS, ...REPORTER_SPECS]) {{\n\
           try {{ primeRequire(spec); }} catch {{}}\n\
         }}\n"
    );
    let preload_path = paths.runtime_dir.join("bun-preload.mjs");
    let needs_write = std::fs::read_to_string(&preload_path)
        .map(|existing| existing != preload_src)
        .unwrap_or(true);
    if needs_write {
        static PRELOAD_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = PRELOAD_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = paths
            .runtime_dir
            .join(format!(".bun-preload-{}-{seq}.tmp", std::process::id()));
        if let Err(err) = std::fs::write(&tmp, &preload_src) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err).with_context(|| {
                format!("failed to write temporary bun preload {}", tmp.display())
            });
        }
        if let Err(err) = std::fs::rename(&tmp, &preload_path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err).with_context(|| {
                format!("failed to install bun preload {}", preload_path.display())
            });
        }
    }
    Ok(nm_root)
}

fn node_meets_min_version(node_bin: &str) -> Result<(), String> {
    static CACHE: OnceLock<Mutex<HashMap<String, Result<(), String>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(cached) = guard.get(node_bin) {
            return cached.clone();
        }
    }
    let result = (|| -> Result<(), String> {
        let out = std::process::Command::new(node_bin)
            .args(["-p", "process.versions.node"])
            .output()
            .map_err(|e| format!("failed checking Node.js version: {e}"))?;
        if !out.status.success() {
            return Err("failed querying Node.js version".to_string());
        }
        let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let mut parts = raw.split('.');
        let maj = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        let min = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        let pat = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        if (maj, min, pat) >= (22, 18, 0) {
            Ok(())
        } else {
            Err(format!(
                "found Node v{raw}, which lacks unflagged TypeScript + registerHooks support (requires Node.js >= 22.18.0 or Bun)"
            ))
        }
    })();
    if let Ok(mut guard) = cache.lock() {
        guard.insert(node_bin.to_string(), result.clone());
    }
    result
}

fn detect_js_runtime() -> anyhow::Result<(String, bool)> {
    let candidates: Vec<String> = match std::env::var("PLAYRIGHT_JS_RUNTIME") {
        Ok(pref) if !pref.trim().is_empty() => vec![pref.trim().to_string()],
        _ => vec!["bun".to_string(), "node".to_string()],
    };
    let mut rejection_notes = Vec::new();
    for bin in candidates {
        let resolved_opt = if Path::new(&bin).is_absolute() && Path::new(&bin).exists() {
            Some(bin.clone())
        } else {
            let path_var = std::env::var_os("PATH").unwrap_or_default();
            std::env::split_paths(&path_var).find_map(|dir| {
                let p = dir.join(&bin);
                p.is_file().then(|| p.to_string_lossy().to_string())
            })
        };
        if let Some(resolved) = resolved_opt {
            let file_name = Path::new(&resolved)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let is_bun = file_name == "bun" || file_name.starts_with("bun.");
            if !is_bun {
                if let Err(reason) = node_meets_min_version(&resolved) {
                    rejection_notes.push(reason);
                    continue;
                }
            }
            return Ok((resolved, is_bun));
        }
    }
    if !rejection_notes.is_empty() {
        anyhow::bail!("{}", rejection_notes.join("; "));
    }
    anyhow::bail!("neither `bun` nor Node.js >= 22.18.0 found on PATH for running @crewkit/playright specs")
}

fn find_config_path(cwd: &Path, explicit: Option<&str>) -> anyhow::Result<Option<PathBuf>> {
    if let Some(p) = explicit {
        let pb = PathBuf::from(p);
        let abs = if pb.is_absolute() { pb } else { cwd.join(pb) };
        if !abs.exists() {
            anyhow::bail!("config file not found: {}", abs.display());
        }
        return Ok(Some(abs));
    }
    for anc in cwd.ancestors() {
        for name in [
            "playright.config.ts",
            "playright.config.mts",
            "playright.config.cts",
            "playright.config.js",
            "playright.config.mjs",
            "playright.config.cjs",
            "playwright.config.ts",
            "playwright.config.mts",
            "playwright.config.cts",
            "playwright.config.js",
            "playwright.config.mjs",
            "playwright.config.cjs",
        ] {
            let cand = anc.join(name);
            if cand.exists() {
                return Ok(Some(cand));
            }
        }
    }
    Ok(None)
}

struct PreMatchedProjectFiles {
    candidates: HashSet<String>,
    matched: HashMap<String, Vec<String>>,
    error: Option<String>,
}

fn resolve_prematched_files(
    pre: &PreMatchedProjectFiles,
    spec_files: &[PathBuf],
    config_path: &Path,
) -> anyhow::Result<Option<HashMap<String, Vec<String>>>> {
    if let Some(ref err) = pre.error {
        anyhow::bail!(
            "could not apply testMatch/testIgnore from {}: {}",
            config_path.display(),
            err
        );
    }
    let wanted: Vec<String> = spec_files
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    if !wanted.iter().all(|f| pre.candidates.contains(f)) {
        return Ok(None);
    }
    let mut out = HashMap::with_capacity(pre.matched.len());
    for (proj, files) in &pre.matched {
        let matched_set: HashSet<&str> = files.iter().map(String::as_str).collect();
        let filtered: Vec<String> = wanted
            .iter()
            .filter(|f| matched_set.contains(f.as_str()))
            .cloned()
            .collect();
        out.insert(proj.clone(), filtered);
    }
    Ok(Some(out))
}

/// Shared JS glob/RegExp project matcher snippet used by both the consolidated
/// `load_config_and_match_metadata` loader and the `match_project_files` fallback.
const PROJECT_MATCHER_JS: &str = r#"
const POSIX = { alpha: 'a-zA-Z', digit: '0-9', alnum: 'a-zA-Z0-9', upper: 'A-Z', lower: 'a-z', space: '\\s', punct: '!-\\/:-@\\[-`{-~', word: '\\w', xdigit: '0-9a-fA-F' };
const globToRegExp = (raw) => {
  let glob = raw.replace(/^\.\//, '');
  let anchored = false;
  if (glob.startsWith('/') || glob.startsWith('../')) {
    const segs = path.resolve(configDir, glob).split(path.sep).join('/').split('/');
    let i = 0;
    while (i < segs.length && !/[*?[\]{}()!@+\\]/.test(segs[i])) i++;
    let head = segs.slice(0, i).join('/') || '/';
    try { head = fs.realpathSync(head).split(path.sep).join('/'); } catch {}
    glob = [head, ...segs.slice(i)].join('/');
    anchored = true;
  }
  let out = '';
  let braces = 0;
  const groups = [];
  for (let i = 0; i < glob.length; i++) {
    const c = glob[i];
    const n = glob[i + 1];
    if (c === '\\' && n !== undefined) {
      out += /[.*+?^$()|{}\\[\]\/-]/.test(n) ? '\\' + n : n;
      i++;
    } else if ('@?*+'.includes(c) && n === '(') {
      groups.push(c === '@' ? ')' : c === '?' ? ')?' : c === '*' ? ')*' : ')+');
      out += '(?:';
      i++;
    } else if (c === '!' && n === '(') {
      throw new Error('negated extglob "!(...)" is not supported in testMatch/testIgnore: ' + raw);
    } else if (c === ')' && groups.length) out += groups.pop();
    else if (c === '|' && groups.length) out += '|';
    else if (c === '*' && n === '*') {
      if (glob[i + 2] === '/') { out += '(?:.*/)?'; i += 2; } else { out += '.*'; i += 1; }
    } else if (c === '*') out += '[^/]*';
    else if (c === '?') out += '[^/]';
    else if (c === '[') {
      let j = i + 1;
      const negated = glob[j] === '!' || glob[j] === '^';
      if (negated) j++;
      const first = j;
      let end = -1;
      for (; j < glob.length; j++) {
        if (glob[j] === '\\') { j++; continue; }
        if (glob[j] === '[' && glob[j + 1] === ':') { const close = glob.indexOf(':]', j + 2); if (close > 0) { j = close + 1; continue; } }
        if (glob[j] === ']' && j > first) { end = j; break; }
      }
      if (end < 0) out += '\\[';
      else {
        const body = glob.slice(first, end);
        let cls = '';
        for (let k = 0; k < body.length; k++) {
          const ch = body[k];
          if (ch === '[' && body[k + 1] === ':') {
            const close = body.indexOf(':]', k + 2);
            if (close > 0) {
              const name = body.slice(k + 2, close);
              if (!(name in POSIX)) throw new Error('unknown character class "[:' + name + ':]" in testMatch/testIgnore: ' + raw);
              cls += POSIX[name];
              k = close + 1;
              continue;
            }
          }
          if (ch === '\\') {
            const next = body[++k];
            cls += next === undefined ? '\\\\' : ('\\]^-['.includes(next) ? '\\' + next : next);
          } else if (ch === ']' || ch === '^' || ch === '[') cls += '\\' + ch;
          else cls += ch;
        }
        out += (negated ? '(?!/)[^' : '[') + cls + ']';
        i = end;
      }
    } else if (c === '{') { braces++; out += '(?:'; }
    else if (c === '}' && braces) { braces--; out += ')'; }
    else if (c === ',' && braces) out += '|';
    else out += /[.+^$()|{}\\\]]/.test(c) ? '\\' + c : c;
  }
  if (braces || groups.length) {
    throw new Error('unbalanced "' + (braces ? '{' : '(') + '" in testMatch/testIgnore glob: ' + raw);
  }
  return new RegExp((anchored ? '^' : '^(?:.*/)?') + out + '$');
};
const list = (v) => (v === undefined || v === null ? null : (Array.isArray(v) ? v : [v]).map((p) => (p instanceof RegExp ? new RegExp(p.source, p.flags.replace(/[gy]/g, '')) : globToRegExp(String(p)))));
const DEFAULT = /\.(spec|test)\.[cm]?[jt]sx?$/;
const selectFiles = (files, project) => {
  const match = list(project?.testMatch) ?? list(cfg.testMatch);
  const ignore = list(project?.testIgnore) ?? list(cfg.testIgnore) ?? [];
  return files.filter((raw) => {
    const f = raw.split('\\').join('/');
    if (ignore.some((re) => re.test(f))) return false;
    return match ? match.some((re) => re.test(f)) : DEFAULT.test(f);
  });
};
"#;

/// Loads config metadata AND (when the config declares `testMatch`/`testIgnore`) pre-matches
/// candidate project files in a single JS runtime invocation, avoiding a second cold-start.
/// When `explicit_targets` is `Some`, skips walking `baseDir` and matches only the targeted files.
#[allow(clippy::too_many_arguments)]
async fn load_config_and_match_metadata(
    paths: &RuntimePaths,
    runtime_bin: &str,
    is_bun: bool,
    config_path: &Path,
    node_modules_root: &Path,
    pkg_dir: &Path,
    cwd: &Path,
    explicit_targets: Option<&[PathBuf]>,
) -> anyhow::Result<(LoadedConfigMeta, Option<PreMatchedProjectFiles>)> {
    let mut cmd = TokioCommand::new(runtime_bin);
    cmd.env("NODE_PATH", build_node_path_env(node_modules_root));
    if is_bun {
        cmd.arg("--no-install");
        if let Some(preload) = bun_preload_path(node_modules_root) {
            cmd.arg("--preload").arg(preload);
        }
    } else {
        let pkg_index = resolve_index_entrypoint(pkg_dir, false);
        let pkg_reporter = resolve_reporter_entrypoint(pkg_dir, false);
        cmd.arg(build_node_register_hooks_import_arg(&pkg_index, &pkg_reporter, None));
    }

    let skip_base_walk = explicit_targets.is_some();
    let extra_files: Vec<String> = explicit_targets
        .unwrap_or(&[])
        .iter()
        .map(|f| f.to_string_lossy().to_string())
        .collect();
    let input_file = std::env::temp_dir().join(format!(
        "playright-cfg-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    retention::write(
        paths,
        Kind::Temp,
        &input_file,
        &serde_json::to_vec(&serde_json::json!({
            "configPath": config_path.to_string_lossy(),
            "cwd": cwd.to_string_lossy(),
            "skipBaseWalk": skip_base_walk,
            "extraFiles": extra_files,
        }))?,
    )?;

    let script = format!(
        r#"
import {{ pathToFileURL }} from 'node:url';
import fs from 'node:fs';
import path from 'node:path';
const input = JSON.parse(fs.readFileSync(process.env.PLAYRIGHT_CONFIG_INPUT_FILE, 'utf8'));
const m = await import(pathToFileURL(input.configPath).href);
const root = globalThis.__playrightRegistry?.scopeStack?.[0];
for (const hook of ['beforeAll', 'afterAll', 'beforeEach', 'afterEach']) {{
  if (root?.[hook + 'Hooks']?.length)
    throw new Error('Playwright Test did not expect test.' + hook + '() to be called here. Register hooks in a test file, outside configuration imports.');
}}
const cfg = {{ ...(m.default ?? m) }};
const normWaitRe = (v) => (v instanceof RegExp || Object.prototype.toString.call(v) === '[object RegExp]') ? {{ source: v.source, flags: v.flags }} : v;
const normWs = (ws) => ws && typeof ws === 'object' && ws.wait && typeof ws.wait === 'object' && !Array.isArray(ws.wait)
  ? {{ ...ws, wait: {{ ...ws.wait, ...(ws.wait.stdout !== undefined ? {{ stdout: normWaitRe(ws.wait.stdout) }} : {{}}), ...(ws.wait.stderr !== undefined ? {{ stderr: normWaitRe(ws.wait.stderr) }} : {{}}) }} }}
  : ws;
if (Array.isArray(cfg.webServer)) cfg.webServer = cfg.webServer.map(normWs);
else if (cfg.webServer) cfg.webServer = normWs(cfg.webServer);
const has = (o) => !!o && (o.testMatch !== undefined || o.testIgnore !== undefined);
cfg.__hasMatchers = has(cfg) || (cfg.projects ?? []).some(has);
const hasGrep = (o) => !!o && (o.grep !== undefined || o.grepInvert !== undefined);
cfg.__hasProjectGrep = (cfg.projects ?? []).some(hasGrep);
console.log('__PR_CONFIG__:' + JSON.stringify(cfg));
if (cfg.__hasMatchers) {{
  const configDir = path.dirname(input.configPath);
  const cwd = input.cwd;
  {PROJECT_MATCHER_JS}
  const SKIP_DIRS = new Set(['node_modules', '.git', 'target', 'dist', '.playright', '__screenshots__', 'test-results']);
  const SRC_EXTS = ['.ts', '.tsx', '.mts', '.cts', '.js', '.jsx', '.mjs', '.cjs'];
  const isSource = (n) => !n.endsWith('.d.ts') && SRC_EXTS.some((e) => n.endsWith(e));
  const seen = new Set();
  const visitedDirs = new Set();
  const candidates = [];
  let realConfigDir = configDir;
  try {{ realConfigDir = fs.realpathSync(configDir); }} catch {{}}
  const isInsideDir = (target, root) => target === root || target.startsWith(root + path.sep);
  const walk = (dir, confinedRoot = null) => {{
    let realDir = dir;
    try {{ realDir = fs.realpathSync(dir); }} catch {{ return; }}
    if (confinedRoot && !isInsideDir(realDir, confinedRoot)) return;
    if (visitedDirs.has(realDir)) return;
    visitedDirs.add(realDir);
    let entries;
    try {{ entries = fs.readdirSync(dir, {{ withFileTypes: true }}); }} catch {{ return; }}
    for (const ent of entries) {{
      if (SKIP_DIRS.has(ent.name)) continue;
      const p = path.join(dir, ent.name);
      let isDir = ent.isDirectory();
      if (ent.isSymbolicLink()) {{
        if (confinedRoot) {{
          try {{
            const linkReal = fs.realpathSync(p);
            if (!isInsideDir(linkReal, confinedRoot)) continue;
          }} catch {{ continue; }}
        }}
        try {{ isDir = fs.statSync(p).isDirectory(); }} catch {{ continue; }}
      }}
      if (isDir) walk(p, confinedRoot);
      else if (isSource(ent.name)) {{
        let canon = p;
        try {{ canon = fs.realpathSync(p); }} catch {{}}
        if (confinedRoot && !isInsideDir(canon, confinedRoot)) continue;
        if (!seen.has(canon)) {{ seen.add(canon); candidates.push(canon); }}
      }}
    }}
  }};
  if (!input.skipBaseWalk) {{
    try {{
      const baseDir = typeof cfg.testDir === 'string' && cfg.testDir
        ? (path.isAbsolute(cfg.testDir) ? cfg.testDir : path.join(configDir, cfg.testDir))
        : fs.existsSync(path.join(configDir, 'tests')) ? path.join(configDir, 'tests')
        : fs.existsSync(path.join(configDir, 'e2e')) ? path.join(configDir, 'e2e')
        : fs.existsSync(path.join(cwd, 'tests')) ? path.join(cwd, 'tests')
        : fs.existsSync(path.join(cwd, 'e2e')) ? path.join(cwd, 'e2e')
        : configDir;
      walk(baseDir);
      for (const p of cfg.projects ?? []) {{
        if (typeof p?.testDir === 'string' && p.testDir.trim() && !p.testDir.includes('\0')) {{
          const rawTd = p.testDir.trim();
          const projDir = path.isAbsolute(rawTd) ? rawTd : path.resolve(realConfigDir, rawTd);
          // Match Rust `resolve_project_dir`: never pre-walk relative `..`/symlink escapes outside `configDir`.
          let realProj;
          try {{ realProj = fs.realpathSync(projDir); }} catch {{ continue; }}
          if (!path.isAbsolute(rawTd) && (!isInsideDir(projDir, realConfigDir) || !isInsideDir(realProj, realConfigDir))) {{
            continue;
          }}
          if (path.isAbsolute(rawTd)) {{
            let hasSymlink = false;
            const segs = path.resolve(rawTd).split(path.sep).filter(Boolean);
            let cur = path.parse(path.resolve(rawTd)).root;
            for (let idx = 0; idx < segs.length; idx++) {{
              cur = path.join(cur, segs[idx]);
              if (idx >= 1) {{
                try {{ if (fs.lstatSync(cur).isSymbolicLink()) {{ hasSymlink = true; break; }} }} catch {{}}
              }}
            }}
            if (hasSymlink) continue;
          }}
          walk(realProj, path.isAbsolute(rawTd) ? realProj : realConfigDir);
        }}
      }}
    }} catch {{}}
  }}
  for (const f of input.extraFiles ?? []) {{
    if (!seen.has(f)) {{ seen.add(f); candidates.push(f); }}
  }}
  candidates.sort();
  try {{
    const matched = {{ '': selectFiles(candidates, null) }};
    for (const [i, p] of (cfg.projects ?? []).entries()) matched[i] = selectFiles(candidates, p);
    console.log('__PR_MATCH__:' + JSON.stringify({{ candidates, matched }}));
  }} catch (err) {{
    console.log('__PR_MATCH_ERR__:' + JSON.stringify(String(err?.message ?? err)));
  }}
}}
"#
    );
    cmd.env("PLAYRIGHT_CONFIG_INPUT_FILE", &input_file);
    cmd.args(["-e", &script]);
    let out = cmd.output().await;
    retention::discard(paths, &input_file, Kind::Temp);
    let out = out?;
    if !out.status.success() {
        anyhow::bail!(
            "failed to load {}: {}",
            config_path.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let stdout_str = String::from_utf8_lossy(&out.stdout);
    let json_line = stdout_str
        .lines()
        .rev()
        .find_map(|l| l.trim().strip_prefix("__PR_CONFIG__:"))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "config loader did not emit __PR_CONFIG__ marker for {}",
                config_path.display()
            )
        })?;
    let meta: LoadedConfigMeta = serde_json::from_str(json_line).map_err(|e| {
        anyhow::anyhow!("invalid config JSON in {}: {e}", config_path.display())
    })?;

    let prematched = if meta.has_matchers {
        if let Some(err_json) = stdout_str
            .lines()
            .rev()
            .find_map(|l| l.trim().strip_prefix("__PR_MATCH_ERR__:"))
        {
            let err_msg: String =
                serde_json::from_str(err_json).unwrap_or_else(|_| err_json.to_string());
            Some(PreMatchedProjectFiles {
                candidates: HashSet::new(),
                matched: HashMap::new(),
                error: Some(err_msg),
            })
        } else if let Some(match_json) = stdout_str
            .lines()
            .rev()
            .find_map(|l| l.trim().strip_prefix("__PR_MATCH__:"))
        {
            #[derive(Deserialize)]
            struct RawPreMatch {
                candidates: Vec<String>,
                matched: HashMap<String, Vec<String>>,
            }
            serde_json::from_str::<RawPreMatch>(match_json).ok().map(|raw| {
                PreMatchedProjectFiles {
                    candidates: raw.candidates.into_iter().collect(),
                    matched: raw.matched,
                    error: None,
                }
            })
        } else {
            None
        }
    } else {
        None
    };

    Ok((meta, prematched))
}

async fn load_config_metadata(
    runtime_bin: &str,
    is_bun: bool,
    config_path: &Path,
    node_modules_root: &Path,
    pkg_dir: &Path,
) -> anyhow::Result<LoadedConfigMeta> {
    let mut cmd = TokioCommand::new(runtime_bin);
    cmd.env("NODE_PATH", build_node_path_env(node_modules_root));
    if is_bun {
        cmd.arg("--no-install");
        if let Some(preload) = bun_preload_path(node_modules_root) {
            cmd.arg("--preload").arg(preload);
        }
    } else {
        let pkg_index = resolve_index_entrypoint(pkg_dir, false);
        let pkg_reporter = resolve_reporter_entrypoint(pkg_dir, false);
        cmd.arg(build_node_register_hooks_import_arg(&pkg_index, &pkg_reporter, None));
    }
    // The config is imported in a separate process. Hooks registered here
    // (including by imported helpers) would otherwise disappear silently.
    let script = format!(
        "import {{ pathToFileURL }} from 'node:url'; const m = await import(pathToFileURL({:?}).href); \
         const root = globalThis.__playrightRegistry?.scopeStack?.[0]; \
         for (const hook of ['beforeAll', 'afterAll', 'beforeEach', 'afterEach']) {{ \
           if (root?.[hook + 'Hooks']?.length) \
             throw new Error('Playwright Test did not expect test.' + hook + '() to be called here. Register hooks in a test file, outside configuration imports.'); \
         }} \
         const cfg = {{ ...(m.default ?? m) }}; \
         const normWaitRe = (v) => (v instanceof RegExp || Object.prototype.toString.call(v) === '[object RegExp]') ? {{ source: v.source, flags: v.flags }} : v; \
         const normWs = (ws) => ws && typeof ws === 'object' && ws.wait && typeof ws.wait === 'object' && !Array.isArray(ws.wait) \
           ? {{ ...ws, wait: {{ ...ws.wait, ...(ws.wait.stdout !== undefined ? {{ stdout: normWaitRe(ws.wait.stdout) }} : {{}}), ...(ws.wait.stderr !== undefined ? {{ stderr: normWaitRe(ws.wait.stderr) }} : {{}}) }} }} \
           : ws; \
         if (Array.isArray(cfg.webServer)) cfg.webServer = cfg.webServer.map(normWs); \
         else if (cfg.webServer) cfg.webServer = normWs(cfg.webServer); \
         const has = (o) => !!o && (o.testMatch !== undefined || o.testIgnore !== undefined); \
         cfg.__hasMatchers = has(cfg) || (cfg.projects ?? []).some(has); \
         const hasGrep = (o) => !!o && (o.grep !== undefined || o.grepInvert !== undefined); \
         cfg.__hasProjectGrep = (cfg.projects ?? []).some(hasGrep); \
         console.log('__PR_CONFIG__:' + JSON.stringify(cfg));",
        config_path.to_string_lossy()
    );
    cmd.args(["-e", &script]);
    let out = cmd.output().await?;
    if !out.status.success() {
        anyhow::bail!(
            "failed to load {}: {}",
            config_path.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let stdout_str = String::from_utf8_lossy(&out.stdout);
    let json_line = stdout_str
        .lines()
        .rev()
        .find_map(|l| l.trim().strip_prefix("__PR_CONFIG__:"))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "config loader did not emit __PR_CONFIG__ marker for {}",
                config_path.display()
            )
        })?;
    let meta: LoadedConfigMeta = serde_json::from_str(json_line).map_err(|e| {
        anyhow::anyhow!("invalid config JSON in {}: {e}", config_path.display())
    })?;
    Ok(meta)
}

fn split_spec_target_line(raw: &str) -> (&str, Option<u32>) {
    if let Some((left, right)) = raw.rsplit_once(':') {
        if !right.is_empty() && right.chars().all(|c| c.is_ascii_digit()) {
            // Support both `file.spec.ts:line` and `file.spec.ts:line:col`
            if let Some((left2, mid)) = left.rsplit_once(':') {
                if !mid.is_empty() && mid.chars().all(|c| c.is_ascii_digit()) {
                    return (left2, mid.parse::<u32>().ok());
                }
            }
            return (left, right.parse::<u32>().ok());
        }
    }
    (raw, None)
}

type LineFilterMap = HashMap<String, Vec<u32>>;

fn resolve_default_test_dir(cwd: &Path, config_dir: &Path, config_test_dir: Option<&str>) -> PathBuf {
    if let Some(td) = config_test_dir {
        let td_path = Path::new(td);
        if td_path.is_absolute() {
            td_path.to_path_buf()
        } else {
            config_dir.join(td_path)
        }
    } else if config_dir.join("tests").exists() {
        config_dir.join("tests")
    } else if config_dir.join("e2e").exists() {
        config_dir.join("e2e")
    } else if cwd.join("tests").exists() {
        cwd.join("tests")
    } else if cwd.join("e2e").exists() {
        cwd.join("e2e")
    } else {
        config_dir.to_path_buf()
    }
}

fn discover_specs(
    cwd: &Path,
    config_dir: &Path,
    targets: &[String],
    config_test_dir: Option<&str>,
    any_source_file: bool,
) -> anyhow::Result<(Vec<PathBuf>, LineFilterMap)> {
    discover_specs_with_extra_dirs(cwd, config_dir, targets, config_test_dir, &[], any_source_file)
}

fn discover_specs_with_extra_dirs(
    cwd: &Path,
    config_dir: &Path,
    targets: &[String],
    config_test_dir: Option<&str>,
    extra_project_test_dirs: &[PathBuf],
    any_source_file: bool,
) -> anyhow::Result<(Vec<PathBuf>, LineFilterMap)> {
    let mut files = Vec::new();
    let mut line_filters: HashMap<String, Vec<u32>> = HashMap::new();
    let mut seen = HashSet::new();

    let default_base_dir = || resolve_default_test_dir(cwd, config_dir, config_test_dir);

    let push_line = |map: &mut HashMap<String, Vec<u32>>, canon: &Path, ln: u32| {
        let entry = map.entry(canon.to_string_lossy().to_string()).or_default();
        if !entry.contains(&ln) {
            entry.push(ln);
        }
    };

    if targets.is_empty() {
        let base_dir = default_base_dir();
        walk_specs(&base_dir, &mut files, &mut seen, any_source_file);
        for extra in extra_project_test_dirs {
            walk_specs(extra, &mut files, &mut seen, any_source_file);
        }
    } else {
        let mut all_discovered: Option<Vec<PathBuf>> = None;
        for raw in targets {
            let (path_str, line_opt) = split_spec_target_line(raw);
            let p = PathBuf::from(path_str);
            let abs = if p.is_absolute() { p } else { cwd.join(p) };
            if abs.is_dir() {
                walk_specs(&abs, &mut files, &mut seen, any_source_file);
            } else if abs.exists() {
                let canon = abs.canonicalize().unwrap_or(abs);
                if let Some(ln) = line_opt {
                    push_line(&mut line_filters, &canon, ln);
                }
                if seen.insert(canon.clone()) {
                    files.push(canon);
                }
            } else {
                // Playwright-compatible substring / glob matching against discovered specs
                // (e.g. `playright test gaps` or `playright test gaps:2`).
                let candidates = all_discovered.get_or_insert_with(|| {
                    let mut all = Vec::new();
                    let mut s = HashSet::new();
                    walk_specs(&default_base_dir(), &mut all, &mut s, any_source_file);
                    for extra in extra_project_test_dirs {
                        walk_specs(extra, &mut all, &mut s, any_source_file);
                    }
                    all.sort();
                    all
                });
                let glob = playright_engine::shared::GlobMatcher::new(path_str).ok();
                let needle_lower = path_str.replace('\\', "/").to_ascii_lowercase();
                let mut matched_any = false;
                for cand in candidates.iter() {
                    let rel = cand
                        .strip_prefix(cwd)
                        .or_else(|_| cand.strip_prefix(config_dir))
                        .unwrap_or(cand)
                        .to_string_lossy()
                        .replace('\\', "/");
                    let hit = rel.to_ascii_lowercase().contains(&needle_lower)
                        || glob.as_ref().is_some_and(|g| g.is_match(&rel));
                    if hit {
                        matched_any = true;
                        let canon = cand.canonicalize().unwrap_or_else(|_| cand.clone());
                        if let Some(ln) = line_opt {
                            push_line(&mut line_filters, &canon, ln);
                        }
                        if seen.insert(canon.clone()) {
                            files.push(canon);
                        }
                    }
                }
                if !matched_any {
                    anyhow::bail!("test target not found: {}", raw);
                }
            }
        }
    }

    files.sort();
    Ok((files, line_filters))
}

/// `any_source_file`: the config declares its own `testMatch`, so every JS/TS source is a
/// candidate and the matcher decides.
fn walk_specs(dir: &Path, out: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, any_source_file: bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if matches!(
            name,
            "node_modules" | ".git" | "target" | "dist" | ".playright" | "__screenshots__" | "test-results"
        ) {
            continue;
        }
        if p.is_dir() {
            walk_specs(&p, out, seen, any_source_file);
        } else if is_spec_file(name) || (any_source_file && is_source_file(name)) {
            let canon = p.canonicalize().unwrap_or(p);
            if seen.insert(canon.clone()) {
                out.push(canon);
            }
        }
    }
}

fn is_source_file(name: &str) -> bool {
    !name.ends_with(".d.ts")
        && [".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"]
            .iter()
            .any(|ext| name.ends_with(ext))
}

/// Applies the config's and each project's `testMatch` / `testIgnore` (globs or RegExps) to the
/// candidate files, in the JS runtime so RegExp semantics are exactly the user's. The entry
/// keyed `""` is the file set when no project applies.
async fn match_project_files(
    paths: &RuntimePaths,
    launcher: &JsLauncher,
    config_path: &Path,
    candidates: &[PathBuf],
) -> anyhow::Result<HashMap<String, Vec<String>>> {
    let script = format!(
        r#"
import {{ pathToFileURL }} from 'node:url';
import fs from 'node:fs';
import path from 'node:path';
const input = JSON.parse(fs.readFileSync(process.env.PLAYRIGHT_MATCH_INPUT_FILE, 'utf8'));
const m = await import(pathToFileURL(input.configPath).href);
const cfg = m.default ?? m;
const configDir = path.dirname(input.configPath);
{PROJECT_MATCHER_JS}
const result = {{ '': selectFiles(input.files, null) }};
for (const [i, p] of (cfg.projects ?? []).entries()) result[i] = selectFiles(input.files, p);
console.log('__PR_MATCH__:' + JSON.stringify(result));
"#
    );
    let files: Vec<String> = candidates.iter().map(|f| f.to_string_lossy().to_string()).collect();
    // The file list can be large: hand it over in a file, not in the environment.
    // Created exclusively and private to the user: the script imports the config path it names.
    let input_file = std::env::temp_dir().join(format!(
        "playright-match-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    retention::write(
        paths, Kind::Temp, &input_file,
        &serde_json::to_vec(&serde_json::json!({ "configPath": config_path.to_string_lossy(), "files": files }))?,
    )?;
    let mut cmd = launcher.command();
    cmd.env("PLAYRIGHT_MATCH_INPUT_FILE", &input_file);
    cmd.args(["-e", &script]);
    let out = cmd.output().await;
    retention::discard(paths, &input_file, Kind::Temp);
    let out = out?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout
        .lines()
        .rev()
        .find_map(|l| l.trim().strip_prefix("__PR_MATCH__:"))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "could not apply testMatch/testIgnore from {}: {}",
                config_path.display(),
                String::from_utf8_lossy(&out.stderr)
            )
        })?;
    Ok(serde_json::from_str(line)?)
}

fn is_spec_file(name: &str) -> bool {
    name.ends_with(".spec.ts")
        || name.ends_with(".test.ts")
        || name.ends_with(".spec.mts")
        || name.ends_with(".test.mts")
        || name.ends_with(".spec.cts")
        || name.ends_with(".test.cts")
        || name.ends_with(".spec.tsx")
        || name.ends_with(".test.tsx")
        || name.ends_with(".spec.js")
        || name.ends_with(".test.js")
        || name.ends_with(".spec.mjs")
        || name.ends_with(".test.mjs")
        || name.ends_with(".spec.cjs")
        || name.ends_with(".test.cjs")
        || name.ends_with(".spec.jsx")
        || name.ends_with(".test.jsx")
}

fn normalize_reporter_name(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        // Playwright reporters without an equivalent here fall back to the terminal reporter.
        "dot" => "terminal".to_string(),
        other => other.to_string(),
    }
}

/// A reporter to run once the suite ends.
#[derive(Debug, Clone, PartialEq)]
struct Reporter {
    name: String,
    /// Where a machine report (`json`, `junit`) or explicit `blob` (`outputFile`) is written;
    /// for `json`/`junit`, `None` prints it to stdout.
    output_file: Option<PathBuf>,
    /// Output directory for `blob` reports (`outputDir` / `PLAYWRIGHT_BLOB_OUTPUT_DIR`).
    output_dir: Option<PathBuf>,
    /// File name inside `output_dir` for `blob` reports (`fileName` / `PLAYWRIGHT_BLOB_OUTPUT_NAME`).
    file_name: Option<String>,
    /// Resolved options for the `html` reporter (`outputFolder`, `open`, `host`, `port`).
    html_options: Option<crate::html_reporter::HtmlReporterOptions>,
}

impl Reporter {
    fn simple(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            output_file: None,
            output_dir: None,
            file_name: None,
            html_options: None,
        }
    }

    /// The variable naming a machine reporter's output file; `None` for the other reporters.
    fn output_env_var(name: &str) -> Option<&'static str> {
        match name {
            "json" | "playright-json" => Some("PLAYWRIGHT_JSON_OUTPUT_NAME"),
            "junit" => Some("PLAYWRIGHT_JUNIT_OUTPUT_NAME"),
            _ => None,
        }
    }

    fn writes_to_stdout(&self) -> bool {
        Self::output_env_var(&self.name).is_some() && self.output_file.is_none()
    }

    /// Resolves the destination path for a `blob` report, matching Playwright's precedence:
    /// `outputFile` > `outputDir` (default `blob-report`) + `fileName` (default `report.zip` or `report-<shard>.zip`).
    fn blob_output_path(&self, cwd: &Path, shard: Option<ShardSpec>) -> PathBuf {
        if let Some(ref file) = self.output_file {
            return file.clone();
        }
        let dir = self.output_dir.clone().unwrap_or_else(|| cwd.join("blob-report"));
        let name = self.file_name.clone().unwrap_or_else(|| match shard {
            Some(s) => format!("report-{}.zip", s.current),
            None => "report.zip".to_string(),
        });
        dir.join(name)
    }
}

/// Picks the reporters for a run, with each machine report's destination resolved the way
/// Playwright does: the reporter's `outputFile` option (relative to the config directory), else
/// `PLAYWRIGHT_JSON_OUTPUT_NAME` / `PLAYWRIGHT_JUNIT_OUTPUT_NAME` (relative to `cwd`), else stdout.
/// For `blob`, resolves `outputFile`, `outputDir`, and `fileName` from options or the
/// `PLAYWRIGHT_BLOB_OUTPUT_FILE` / `PLAYWRIGHT_BLOB_OUTPUT_DIR` / `PLAYWRIGHT_BLOB_OUTPUT_NAME`
/// environment variables.
fn choose_reporters(
    cli_arg: Option<&str>,
    cfg_val: Option<&serde_json::Value>,
    config_dir: &Path,
    cwd: &Path,
    env: impl Fn(&str) -> Option<String>,
) -> Vec<Reporter> {
    struct RawReporter {
        name: String,
        output_file: Option<String>,
        output_dir: Option<String>,
        file_name: Option<String>,
        raw_opts: Option<serde_json::Value>,
    }
    let mut raw: Vec<RawReporter> = Vec::new();
    let non_empty_str = |v: Option<&serde_json::Value>, key: &str| -> Option<String> {
        v.and_then(|opts| opts.get(key))
            .and_then(|f| f.as_str())
            .filter(|f| !f.is_empty())
            .map(str::to_string)
    };
    if let Some(r) = cli_arg {
        for part in r.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            raw.push(RawReporter {
                name: part.to_string(),
                output_file: None,
                output_dir: None,
                file_name: None,
                raw_opts: None,
            });
        }
    } else if let Some(v) = cfg_val {
        if let Some(s) = v.as_str() {
            raw.push(RawReporter {
                name: s.to_string(),
                output_file: None,
                output_dir: None,
                file_name: None,
                raw_opts: None,
            });
        } else if let Some(arr) = v.as_array() {
            for x in arr {
                if let Some(s) = x.as_str() {
                    raw.push(RawReporter {
                        name: s.to_string(),
                        output_file: None,
                        output_dir: None,
                        file_name: None,
                        raw_opts: None,
                    });
                } else if let Some(name) = x.as_array().and_then(|t| t.first()).and_then(|n| n.as_str()) {
                    let opts = x.get(1);
                    raw.push(RawReporter {
                        name: name.to_string(),
                        output_file: non_empty_str(opts, "outputFile"),
                        output_dir: non_empty_str(opts, "outputDir"),
                        file_name: non_empty_str(opts, "fileName"),
                        raw_opts: opts.cloned(),
                    });
                }
            }
        }
    }

    let mut list: Vec<Reporter> = Vec::new();
    for entry in raw {
        let name = normalize_reporter_name(&entry.name);
        if list.iter().any(|r| r.name == name) {
            continue;
        }
        let html_options = if name == "html" {
            Some(crate::html_reporter::HtmlReporterOptions::resolve(
                entry.raw_opts.as_ref(),
                config_dir,
                cwd,
                &env,
            ))
        } else {
            None
        };
        let (output_file, output_dir, file_name) = if name == "blob" {
            let file = entry
                .output_file
                .map(|f| config_dir.join(f))
                .or_else(|| {
                    env("PLAYWRIGHT_BLOB_OUTPUT_FILE")
                        .filter(|f| !f.is_empty())
                        .map(|f| cwd.join(f))
                });
            let dir = entry
                .output_dir
                .map(|d| config_dir.join(d))
                .or_else(|| {
                    env("PLAYWRIGHT_BLOB_OUTPUT_DIR")
                        .filter(|d| !d.is_empty())
                        .map(|d| cwd.join(d))
                });
            let fname = entry.file_name.or_else(|| {
                env("PLAYWRIGHT_BLOB_OUTPUT_NAME").filter(|n| !n.is_empty())
            });
            (file, dir, fname)
        } else {
            let file = Reporter::output_env_var(&name).and_then(|var| {
                entry
                    .output_file
                    .map(|f| config_dir.join(f))
                    .or_else(|| env(var).filter(|f| !f.is_empty()).map(|f| cwd.join(f)))
                    .or_else(|| {
                        (name == "json" || name == "playright-json")
                            .then(|| env("PLAYWRIGHT_JSON_OUTPUT_FILE"))
                            .flatten()
                            .filter(|f| !f.is_empty())
                            .map(|f| cwd.join(f))
                    })
            });
            (file, None, None)
        };
        list.push(Reporter {
            name,
            output_file,
            output_dir,
            file_name,
            html_options,
        });
    }
    // `github` only adds the workflow-command annotations; the terminal list is kept next to
    // it so choosing `github` alone loses none of the human-readable output.
    if let Some(pos) = list.iter().position(|r| r.name == "github") {
        if !list.iter().any(|r| matches!(r.name.as_str(), "terminal" | "list" | "line")) {
            list.insert(pos, Reporter::simple("terminal"));
        }
    }
    if list.is_empty() {
        list.push(Reporter::simple("terminal"));
    }
    list
}

/// Prints a machine report, or writes it to the reporter's `outputFile`.
fn emit_machine_report(reporter: &Reporter, body: &str) -> anyhow::Result<()> {
    match &reporter.output_file {
        // Unlike the copies kept in the results directory, a file the user asked for must exist.
        Some(path) => path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(path, body))
            .map_err(|e| {
                anyhow::anyhow!("failed to write the {} report to {}: {e}", reporter.name, path.display())
            }),
        None => {
            println!("{body}");
            Ok(())
        }
    }
}

/// Escapes the message of a GitHub Actions workflow command.
fn github_escape_data(s: &str) -> String {
    strip_ansi(s)
        .replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

/// Escapes a property value (`file=`, `title=`…) of a GitHub Actions workflow command.
fn github_escape_property(s: &str) -> String {
    github_escape_data(s).replace(':', "%3A").replace(',', "%2C")
}

/// Splits `file:line[:col]`. Paths may themselves contain `:` (`C:\…`), so parse from the right.
fn parse_error_location(at: &str) -> Option<(String, u32, Option<u32>)> {
    let (rest, last) = at.rsplit_once(':')?;
    let last: u32 = last.parse().ok()?;
    if let Some((file, line)) = rest.rsplit_once(':') {
        if let (false, Ok(line)) = (file.is_empty(), line.parse::<u32>()) {
            return Some((file.to_string(), line, Some(last)));
        }
    }
    Some((rest.to_string(), last, None))
}

/// Formats a duration in milliseconds concisely, matching Playwright's reporter style.
fn format_duration_short(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{:.1}m", ms as f64 / 60_000.0)
    }
}

/// Relative POSIX-style path for reporters (relative to `base`, falling back to the raw path).
fn reporter_rel_path(file: &str, base: &Path) -> String {
    let p = Path::new(file);
    p.strip_prefix(base).unwrap_or(p).to_string_lossy().replace('\\', "/")
}

/// Playwright-style test title (`[project] › rel/file.spec.ts:line › suite › test (repeat #N)`).
fn format_test_title(r: &TestResultEvent, base: &Path) -> String {
    let test_file = reporter_rel_path(&r.file, base);
    let mut parts: Vec<String> = Vec::new();
    if !r.project_name.is_empty() {
        parts.push(format!("[{}]", r.project_name));
    }
    if r.line == 0 && r.title_path.is_empty() {
        parts.push(r.title.clone());
    } else {
        parts.push(if r.line > 0 { format!("{test_file}:{}", r.line) } else { test_file });
        if r.title_path.is_empty() {
            parts.push(r.title.clone());
        } else {
            parts.extend(r.title_path.iter().cloned());
        }
    }
    parts.join(" › ") + &r.repeat_suffix()
}

/// The worker sends the registration line only. For a direct test call the
/// opening parenthesis gives Playwright's one-based column. Omit ambiguous
/// columns and avoid reading source files from imported blob reports.
fn declaration_columns(file: &str, cwd: &Path) -> HashMap<u32, usize> {
    let Ok(path) = Path::new(file).canonicalize() else { return HashMap::new() };
    if !path.starts_with(cwd) || !path.is_file() {
        return HashMap::new();
    }
    let Ok(source) = std::fs::read_to_string(path) else { return HashMap::new() };
    source.lines().enumerate().filter_map(|(i, line)| {
        let (callee, args) = line.split_once('(')?;
        if !matches!(callee.trim(), "test" | "test.only" | "test.skip" | "test.fixme")
            || args.contains("test(")
        {
            return None;
        }
        Some((i as u32 + 1, callee.encode_utf16().count() + 1))
    }).collect()
}

fn format_progress_line(index: usize, total: usize, r: &TestResultEvent, base: &Path, column: Option<usize>) -> String {
    let mut location = reporter_rel_path(&r.file, base);
    if r.line > 0 {
        location.push_str(&format!(":{}", r.line));
        if let Some(col) = column {
            location.push_str(&format!(":{col}"));
        }
    }
    let project = if r.project_name.is_empty() || r.project_name == r.engine {
        String::new()
    } else {
        format!("[{}] ", r.project_name)
    };
    let title = if r.title_path.is_empty() { r.title.clone() } else { r.title_path.join(" › ") };
    format!("[{index}/{total}] {project}{location} › {title}{}", r.repeat_suffix())
}

/// Formats one streaming line for Playwright's `list` reporter as a test finishes.
fn format_list_line(index: usize, r: &TestResultEvent, base: &Path) -> String {
    let symbol = match r.status.as_str() {
        "passed" => "✓",
        "skipped" => "-",
        _ => "✘",
    };
    let mut line = format!("  {symbol}  {index} {}", format_test_title(r, base));
    if r.retry > 0 {
        line.push_str(&format!(" (retry #{})", r.retry));
    }
    if r.status != "skipped" {
        line.push_str(&format!(" ({})", format_duration_short(r.duration_ms)));
    }
    line
}

/// Thread-safe live state for the `list` reporter, printing one line per test as it finishes.
struct LiveListReporter {
    base: PathBuf,
    machine_stdout: bool,
    write_lock: Mutex<usize>,
}

impl LiveListReporter {
    fn new(base: PathBuf, machine_stdout: bool) -> Self {
        Self {
            base,
            machine_stdout,
            write_lock: Mutex::new(1),
        }
    }

    fn on_result(&self, r: &TestResultEvent) {
        let mut next_idx = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let idx = *next_idx;
        *next_idx += 1;
        let line = format_list_line(idx, r, &self.base);
        forward_line(self.machine_stdout, &line);
    }
}

/// The `::error` workflow command GitHub turns into an annotation for a failed test, as
/// Playwright's `github` reporter prints it. Paths are made relative to `base` (the workspace).
fn github_annotation(r: &TestResultEvent, base: &Path) -> Option<String> {
    if r.status != "failed" {
        return None;
    }
    let (file, line, col) = r
        .error_location
        .as_deref()
        .and_then(parse_error_location)
        .unwrap_or_else(|| (r.file.clone(), r.line, None));

    let title = format_test_title(r, base);

    let mut message = r.error_message.clone().unwrap_or_else(|| "failed".to_string());
    for (label, value) in [("Locator", &r.locator), ("Expected", &r.expected), ("Received", &r.actual)] {
        if let Some(v) = value {
            let detail = format!("{label}: {v}");
            if !strip_ansi(&message).contains(&detail) {
                message.push('\n');
                message.push_str(&detail);
            }
        }
    }

    let mut props = vec![format!("file={}", github_escape_property(&reporter_rel_path(&file, base)))];
    if line > 0 {
        props.push(format!("line={line}"));
    }
    if let Some(col) = col {
        props.push(format!("col={col}"));
    }
    props.push(format!("title={}", github_escape_property(&title)));
    Some(format!("::error {}::{}", props.join(","), github_escape_data(&message)))
}

/// The `::warning` workflow command for a flaky test (passed on a retry).
fn github_flaky_annotation(r: &TestResultEvent, base: &Path) -> Option<String> {
    if r.status != "passed" || r.retry == 0 {
        return None;
    }
    let title = format_test_title(r, base);
    let mut props = vec![format!("file={}", github_escape_property(&reporter_rel_path(&r.file, base)))];
    if r.line > 0 {
        props.push(format!("line={}", r.line));
    }
    props.push(format!("title={}", github_escape_property(&title)));
    let msg = format!(
        "Flaky test: passed on retry #{} ({})",
        r.retry,
        format_duration_short(r.duration_ms)
    );
    Some(format!("::warning {}::{}", props.join(","), github_escape_data(&msg)))
}

/// `::notice` workflow commands for tests slower than `slow_cfg.threshold_ms`, slowest first,
/// capped at `slow_cfg.max` (when `max > 0`).
fn github_slow_annotations(
    results: &[TestResultEvent],
    base: &Path,
    slow_cfg: Option<&ReportSlowTestsConfig>,
) -> Vec<String> {
    let Some(cfg) = slow_cfg else {
        return Vec::new();
    };
    let mut slow: Vec<&TestResultEvent> = results
        .iter()
        .filter(|r| (r.status == "passed" || r.status == "failed") && r.duration_ms > cfg.threshold_ms)
        .collect();
    slow.sort_by_key(|b| std::cmp::Reverse(b.duration_ms));
    if cfg.max > 0 {
        slow.truncate(cfg.max);
    }
    slow.into_iter()
        .map(|r| {
            let title = format_test_title(r, base);
            let mut props = vec![format!("file={}", github_escape_property(&reporter_rel_path(&r.file, base)))];
            if r.line > 0 {
                props.push(format!("line={}", r.line));
            }
            props.push(format!("title={}", github_escape_property(&title)));
            let msg = format!(
                "Slow test took {} (threshold {})",
                format_duration_short(r.duration_ms),
                format_duration_short(cfg.threshold_ms),
            );
            format!("::notice {}::{}", props.join(","), github_escape_data(&msg))
        })
        .collect()
}

/// All GitHub Actions workflow commands for a suite run: `::error` for failed tests,
/// `::warning` for flaky tests, and `::notice` for slow tests.
fn github_annotations(
    results: &[TestResultEvent],
    base: &Path,
    slow_cfg: Option<&ReportSlowTestsConfig>,
) -> Vec<String> {
    let mut lines: Vec<String> = results.iter().filter_map(|r| github_annotation(r, base)).collect();
    lines.extend(results.iter().filter_map(|r| github_flaky_annotation(r, base)));
    lines.extend(github_slow_annotations(results, base, slow_cfg));
    lines
}

#[allow(clippy::too_many_arguments)]
fn render_report(
    paths: &RuntimePaths,
    reporter: &Reporter,
    results: &[TestResultEvent],
    elapsed_ms: u64,
    total_rss_mb: Option<f64>,
    results_dir: &Path,
    list_base: &Path,
    cwd: &Path,
    shard: Option<ShardSpec>,
    machine_stdout: bool,
    streamed_list: bool,
    slow_tests_cfg: Option<&ReportSlowTestsConfig>,
    metadata: &serde_json::Map<String, serde_json::Value>,
) -> anyhow::Result<()> {
    let save_report = |name: &str, data: &[u8]| {
        let path = results_dir.join(name);
        // The runner owns these fixed names in its results directory: the new report
        // replaces any earlier one, so CI and agents never read stale results.
        if let Err(e) = retention::write_report(paths, Kind::Results, &path, data) {
            eprintln!("[playright] could not save {}: {e}", path.display());
        }
    };
    let passed = results.iter().filter(|r| r.status == "passed").count();
    let failed = results.iter().filter(|r| r.status == "failed").count();
    let skipped = results.iter().filter(|r| r.status == "skipped").count();
    let interrupted = results.iter().filter(|r| r.status == "interrupted").count();

    match reporter.name.as_str() {
        // Playwright's `null` reporter prints nothing.
        "null" => {}
        "blob" => {
            let out_path = reporter.blob_output_path(cwd, shard);
            let meta = crate::blob_report::BlobMetadata::new(shard, elapsed_ms, total_rss_mb);
            crate::blob_report::write_blob_report(&out_path, &meta, results)?;
        }
        "html" => {
            let html_opts = reporter
                .html_options
                .clone()
                .unwrap_or_else(|| crate::html_reporter::HtmlReporterOptions::default_for_cwd(cwd));
            crate::html_reporter::write_html_report(
                &html_opts.output_folder,
                results,
                elapsed_ms,
                total_rss_mb,
                list_base,
                metadata,
            )?;
            let display_dir = reporter_rel_path(
                &html_opts.output_folder.to_string_lossy(),
                cwd,
            );
            let has_failures = failed > 0 || interrupted > 0;
            let will_auto_open = streamed_list
                && !machine_stdout
                && std::io::IsTerminal::is_terminal(&std::io::stdout())
                && html_opts.open.should_open(has_failures, is_ci_env());
            if !will_auto_open {
                let cmd_hint = if display_dir == crate::html_reporter::DEFAULT_REPORT_DIR {
                    "playright show-report".to_string()
                } else {
                    format!("playright show-report {display_dir}")
                };
                forward_line(
                    machine_stdout,
                    &format!("\nTo open last HTML report run:\n\n  {cmd_hint}\n"),
                );
            }
        }
        "github" => {
            // GitHub resolves annotation paths against the repository checkout. Spec paths are
            // canonical, so the base must be too (a checkout reached through a symlink).
            let base = std::env::var_os("GITHUB_WORKSPACE")
                .filter(|w| !w.is_empty())
                .map(PathBuf::from)
                .or_else(|| std::env::current_dir().ok())
                .map(|b| b.canonicalize().unwrap_or(b))
                .unwrap_or_default();
            for line in github_annotations(results, &base, slow_tests_cfg) {
                // The runner reads workflow commands from stderr too, so a JSON / JUnit
                // report sharing stdout stays parseable.
                forward_line(machine_stdout, &line);
            }
        }
        "list" | "line" => {
            if reporter.name == "line" {
                let mut locations = HashMap::new();
                for (i, r) in results.iter().enumerate() {
                    let column = if streamed_list && r.line > 0 {
                        let lines = locations.entry(&r.file).or_insert_with(|| declaration_columns(&r.file, cwd));
                        lines.get(&r.line).copied()
                    } else {
                        None
                    };
                    let line = format_progress_line(i + 1, results.len(), r, list_base, column);
                    forward_line(machine_stdout, &line);
                }
            } else if !streamed_list {
                for (i, r) in results.iter().enumerate() {
                    forward_line(machine_stdout, &format_list_line(i + 1, r, list_base));
                }
            }
            let failed_results: Vec<&TestResultEvent> =
                results.iter().filter(|r| r.status == "failed").collect();
            let flaky_results: Vec<&TestResultEvent> =
                results.iter().filter(|r| r.status == "passed" && r.retry > 0).collect();
            let clean_passed = results
                .iter()
                .filter(|r| r.status == "passed" && r.retry == 0)
                .count();

            if !failed_results.is_empty() {
                forward_line(machine_stdout, "");
                for (i, r) in failed_results.iter().enumerate() {
                    forward_line(
                        machine_stdout,
                        &format!("  {}) {}", i + 1, format_test_title(r, list_base)),
                    );
                    match r.error_location {
                        Some(ref at) => forward_line(machine_stdout, &format!("        at {at}")),
                        None if r.line > 0 => forward_line(
                            machine_stdout,
                            &format!("        at {}:{}", reporter_rel_path(&r.file, list_base), r.line),
                        ),
                        None => {}
                    }
                    if let Some(ref msg) = r.error_message {
                        for line in msg.lines() {
                            forward_line(machine_stdout, &format!("        {line}"));
                        }
                    }
                    let msg_has_expected = r
                        .error_message
                        .as_deref()
                        .is_some_and(|m| m.contains("Expected:") || m.contains("Expected "));
                    let msg_has_received = r
                        .error_message
                        .as_deref()
                        .is_some_and(|m| m.contains("Received:") || m.contains("Received "));
                    if let Some(ref loc) = r.locator {
                        forward_line(machine_stdout, &format!("        Locator:  {loc}"));
                    }
                    if !msg_has_expected {
                        if let Some(ref exp) = r.expected {
                            forward_line(machine_stdout, &format!("        Expected: {exp}"));
                        }
                    }
                    if !msg_has_received {
                        if let Some(ref act) = r.actual {
                            forward_line(machine_stdout, &format!("        Received: {act}"));
                        }
                    }
                    if let Some(near) = r.near_matches.as_ref().filter(|n| !n.is_empty()) {
                        let listed: Vec<String> = near
                            .iter()
                            .map(|m| format!("[{}] {:?}", m.role, m.name))
                            .collect();
                        forward_line(machine_stdout, &format!("        Near matches: {}", listed.join(", ")));
                    }
                    if let Some(top) = r.heal_suggestions.first() {
                        forward_line(
                            machine_stdout,
                            &format!(
                                "        Heal suggestion ({:.0}%): {} — run `playright fix` to apply",
                                top.confidence * 100.0,
                                top.locator_expr
                            ),
                        );
                    }
                    if let Some(ref dp) = r.diff_paths {
                        forward_line(machine_stdout, &format!("        expected: {}", dp.expected));
                        forward_line(machine_stdout, &format!("        actual:   {}", dp.actual));
                        if let Some(ref d) = dp.diff {
                            forward_line(machine_stdout, &format!("        diff:     {d}"));
                        }
                    }
                    if let Some(ref som) = r.failure_som_path {
                        forward_line(machine_stdout, &format!("        frame: {som}"));
                    }
                    if let Some(ref diag) = r.diagnosis {
                        if diag.category != crate::flake_diagnosis::FlakeCategory::Unknown {
                            forward_line(machine_stdout, &format!("        {}", diag.compact_line()));
                        }
                    }
                }
            }

            let ram_note = total_rss_mb
                .map(|m| format!(" | playrightd RAM: {m:.1} MB"))
                .unwrap_or_default();
            let dur = format_duration_short(elapsed_ms);
            forward_line(machine_stdout, "");
            if !failed_results.is_empty() {
                forward_line(machine_stdout, &format!("  {} failed", failed_results.len()));
                for r in &failed_results {
                    forward_line(machine_stdout, &format!("    {}", format_test_title(r, list_base)));
                }
            }
            if !flaky_results.is_empty() {
                forward_line(machine_stdout, &format!("  {} flaky", flaky_results.len()));
                for r in &flaky_results {
                    forward_line(machine_stdout, &format!("    {}", format_test_title(r, list_base)));
                    if let Some(ref diag) = r.diagnosis {
                        if diag.category != crate::flake_diagnosis::FlakeCategory::Unknown {
                            forward_line(machine_stdout, &format!("      {}", diag.compact_line()));
                        }
                    }
                }
            }
            if interrupted > 0 {
                forward_line(machine_stdout, &format!("  {interrupted} interrupted"));
            }
            if skipped > 0 {
                forward_line(machine_stdout, &format!("  {skipped} skipped"));
            }
            if clean_passed > 0 || (failed_results.is_empty() && flaky_results.is_empty() && skipped == 0 && interrupted == 0) {
                forward_line(machine_stdout, &format!("  {clean_passed} passed ({dur}){ram_note}"));
            } else if !ram_note.is_empty() {
                forward_line(machine_stdout, &format!("  ({dur}){ram_note}"));
            } else {
                forward_line(machine_stdout, &format!("  ({dur})"));
            }
        }
        "json" => {
            let body = build_playwright_json_report(
                results,
                elapsed_ms,
                total_rss_mb,
                list_base,
                cwd,
                metadata,
            )?;
            let _ = std::fs::create_dir_all(results_dir);
            save_report("results.json", body.as_bytes());
            emit_machine_report(reporter, &body)?;
        }
        "playright-json" => {
            #[derive(Serialize)]
            #[serde(rename_all = "camelCase")]
            struct JsonReportStats {
                passed: usize,
                failed: usize,
                skipped: usize,
                interrupted: usize,
                duration_ms: u64,
                daemon_total_rss_mb: Option<f64>,
            }
            #[derive(Serialize)]
            struct JsonReportConfig<'a> {
                metadata: &'a serde_json::Map<String, serde_json::Value>,
            }
            #[derive(Serialize)]
            struct JsonReport<'a> {
                stats: JsonReportStats,
                config: JsonReportConfig<'a>,
                tests: &'a [TestResultEvent],
            }
            let payload = JsonReport {
                stats: JsonReportStats {
                    passed,
                    failed,
                    skipped,
                    interrupted,
                    duration_ms: elapsed_ms,
                    daemon_total_rss_mb: total_rss_mb,
                },
                config: JsonReportConfig { metadata },
                tests: results,
            };
            let _ = std::fs::create_dir_all(results_dir);
            let body = serde_json::to_string_pretty(&payload)?;
            save_report("results.json", body.as_bytes());
            emit_machine_report(reporter, &body)?;
        }
        "junit" => {
            let mut xml = format!(
                "<testsuite tests=\"{}\" failures=\"{}\" skipped=\"{}\" time=\"{:.3}\">\n",
                results.len(),
                failed,
                skipped + interrupted,
                elapsed_ms as f64 / 1000.0
            );
            for r in results {
                let name = xml_escape(&(r.titlePath_str() + &r.repeat_suffix()));
                let cls = xml_escape(&r.file);
                let sec = r.duration_ms as f64 / 1000.0;
                xml.push_str(&format!(
                    "  <testcase classname=\"{cls}\" name=\"{name}\" time=\"{sec:.3}\""
                ));
                if r.status == "failed" {
                    let msg = xml_escape(r.error_message.as_deref().unwrap_or("failed"));
                    xml.push_str(&format!(">\n    <failure message=\"{msg}\" />\n  </testcase>\n"));
                } else if r.status == "skipped" {
                    xml.push_str(">\n    <skipped />\n  </testcase>\n");
                } else if r.status == "interrupted" {
                    xml.push_str(">\n    <skipped message=\"interrupted\" />\n  </testcase>\n");
                } else {
                    xml.push_str(" />\n");
                }
            }
            xml.push_str("</testsuite>\n");
            let _ = std::fs::create_dir_all(results_dir);
            save_report("junit.xml", xml.as_bytes());
            emit_machine_report(reporter, &xml)?;
        }
        "agent" => {
            for r in results {
                let proj = if r.project_name.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", r.project_name)
                };
                if r.status == "passed" {
                    println!(
                        "PASS  {}:{} > {}{}{} ({}ms){}",
                        r.file,
                        r.line,
                        r.titlePath_str(),
                        r.repeat_suffix(),
                        proj,
                        r.duration_ms,
                        if r.retry > 0 {
                            format!(" [flaky, retry #{}]", r.retry)
                        } else {
                            String::new()
                        }
                    );
                    if let Some(ref diag) = r.diagnosis {
                        if diag.category != crate::flake_diagnosis::FlakeCategory::Unknown {
                            println!("  {}", diag.compact_line());
                            println!("    Suggestion: {}", diag.suggestion);
                        }
                    }
                } else if r.status == "skipped" {
                    println!("SKIP  {}:{} > {}{}", r.file, r.line, r.titlePath_str(), r.repeat_suffix());
                } else if r.status == "interrupted" {
                    println!("INTR  {}:{} > {}{}", r.file, r.line, r.titlePath_str(), r.repeat_suffix());
                } else {
                    println!(
                        "FAIL  {}:{} > {}{}{} ({}ms)",
                        r.file,
                        r.line,
                        r.titlePath_str(),
                        r.repeat_suffix(),
                        proj,
                        r.duration_ms
                    );
                    if let Some(ref at) = r.error_location {
                        println!("  At: {at}");
                    }
                    if let Some(ref msg) = r.error_message {
                        println!("  Error: {msg}");
                    }
                    let msg_has_expected = r
                        .error_message
                        .as_deref()
                        .is_some_and(|m| m.contains("Expected:") || m.contains("Expected "));
                    let msg_has_received = r
                        .error_message
                        .as_deref()
                        .is_some_and(|m| m.contains("Received:") || m.contains("Received "));
                    if let Some(ref loc) = r.locator {
                        println!("    Locator: {loc}");
                    }
                    if !msg_has_expected {
                        if let Some(ref exp) = r.expected {
                            println!("    Expected: {exp}");
                        }
                    }
                    if !msg_has_received {
                        if let Some(ref act) = r.actual {
                            println!("    Received: {act}");
                        }
                    }
                    if let Some(ref near) = r.near_matches {
                        if !near.is_empty() {
                            println!("\n  Near Matches on Page:");
                            for (i, m) in near.iter().enumerate() {
                                println!("    {}. [role={}] {:?}", i + 1, m.role, m.name);
                            }
                        }
                    }
                    if let Some(top) = r.heal_suggestions.first() {
                        println!(
                            "  Heal suggestion ({:.0}%): {} — run `playright fix` to apply",
                            top.confidence * 100.0,
                            top.locator_expr
                        );
                    }
                    if r.failure_som_path.is_some() || r.diff_paths.is_some() {
                        println!("\n  Visual Evidence:");
                        if let Some(ref som) = r.failure_som_path {
                            println!("    Failure Snapshot (SoM): {som}");
                        }
                        if let Some(ref dp) = r.diff_paths {
                            println!("    Expected: {}", dp.expected);
                            println!("    Actual:   {}", dp.actual);
                            if let Some(ref d) = dp.diff {
                                println!("    Diff:     {d}");
                            }
                        }
                    }
                    if !r.telemetry_events.is_empty() {
                        println!("\n  Telemetry Window (last {} events before failure):", r.telemetry_events.len());
                        for ev in &r.telemetry_events {
                            let kind = &ev["kind"];
                            match kind["type"].as_str().unwrap_or("") {
                                "http_failure" => {
                                    println!(
                                        "    [network] HTTP {} {} {} -> {}",
                                        kind["status"],
                                        kind["method"].as_str().unwrap_or(""),
                                        kind["url"].as_str().unwrap_or(""),
                                        kind["body_preview"].as_str().unwrap_or("")
                                    );
                                }
                                "console_error" | "uncaught_error" => {
                                    println!(
                                        "    [console.error] {}",
                                        kind["message"].as_str().unwrap_or("")
                                    );
                                }
                                other => {
                                    println!("    [{other}] {}", kind);
                                }
                            }
                        }
                    }
                    if let Some(ref diag) = r.diagnosis {
                        if diag.category != crate::flake_diagnosis::FlakeCategory::Unknown {
                            println!("\n  {}", diag.compact_line());
                            for ev_line in &diag.evidence {
                                println!("    - {ev_line}");
                            }
                            println!("    Suggestion: {}", diag.suggestion);
                        }
                    }
                    println!("\n  Re-run single test:\n    playright test {}:{}\n", r.file, r.line);
                }
            }
            let ram_note = total_rss_mb
                .map(|m| format!(" | playrightd RAM: {m:.1} MB"))
                .unwrap_or_default();
            println!(
                "{passed} passed, {failed} failed, {skipped} skipped{} in {elapsed_ms}ms{ram_note}",
                if interrupted > 0 { format!(", {interrupted} interrupted") } else { String::new() }
            );
        }
        _ => {
            for r in results {
                let tag = match r.status.as_str() {
                    "passed" => "PASS",
                    "skipped" => "SKIP",
                    "interrupted" => "INTR",
                    _ => "FAIL",
                };
                let proj = if r.project_name.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", r.project_name)
                };
                println!(
                    "  {tag}  {}{}{} ({}ms)",
                    r.titlePath_str(),
                    r.repeat_suffix(),
                    proj,
                    r.duration_ms
                );
                if r.status == "failed" {
                    match r.error_location {
                        Some(ref at) => println!("        at {at}"),
                        None => println!("        at {}:{}", r.file, r.line),
                    }
                    if let Some(ref msg) = r.error_message {
                        for line in msg.lines() {
                            println!("        {line}");
                        }
                    }
                    let msg_has_expected = r
                        .error_message
                        .as_deref()
                        .is_some_and(|m| m.contains("Expected:") || m.contains("Expected "));
                    let msg_has_received = r
                        .error_message
                        .as_deref()
                        .is_some_and(|m| m.contains("Received:") || m.contains("Received "));
                    if let Some(ref loc) = r.locator {
                        println!("        Locator:  {loc}");
                    }
                    if !msg_has_expected {
                        if let Some(ref exp) = r.expected {
                            println!("        Expected: {exp}");
                        }
                    }
                    if !msg_has_received {
                        if let Some(ref act) = r.actual {
                            println!("        Received: {act}");
                        }
                    }
                    if let Some(near) = r.near_matches.as_ref().filter(|n| !n.is_empty()) {
                        let listed: Vec<String> = near
                            .iter()
                            .map(|m| format!("[{}] {:?}", m.role, m.name))
                            .collect();
                        println!("        Near matches: {}", listed.join(", "));
                    }
                    if let Some(top) = r.heal_suggestions.first() {
                        println!(
                            "        Heal suggestion ({:.0}%): {} — run `playright fix` to apply",
                            top.confidence * 100.0,
                            top.locator_expr
                        );
                    }
                    if let Some(ref dp) = r.diff_paths {
                        println!("        expected: {}", dp.expected);
                        println!("        actual:   {}", dp.actual);
                        if let Some(ref d) = dp.diff {
                            println!("        diff:     {d}");
                        }
                    }
                    if let Some(ref som) = r.failure_som_path {
                        println!("        frame: {som}");
                    }
                    if let Some(ref diag) = r.diagnosis {
                        if diag.category != crate::flake_diagnosis::FlakeCategory::Unknown {
                            println!("        {}", diag.compact_line());
                        }
                    }
                } else if let Some(ref diag) = r.diagnosis {
                    if diag.category != crate::flake_diagnosis::FlakeCategory::Unknown {
                        println!("        {}", diag.compact_line());
                    }
                }
            }
            let ram_note = total_rss_mb
                .map(|m| format!(" | playrightd RAM: {m:.1} MB"))
                .unwrap_or_default();
            println!(
                "\n{passed} passed, {failed} failed, {skipped} skipped{} in {elapsed_ms}ms{ram_note}",
                if interrupted > 0 { format!(", {interrupted} interrupted") } else { String::new() }
            );
        }
    }

    Ok(())
}

/// Builds a Playwright-compatible JSON report (`{ config, suites, errors, stats }`).
fn build_playwright_json_report(
    results: &[TestResultEvent],
    elapsed_ms: u64,
    total_rss_mb: Option<f64>,
    list_base: &Path,
    cwd: &Path,
    metadata: &serde_json::Map<String, serde_json::Value>,
) -> anyhow::Result<String> {
    use std::collections::BTreeMap;

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct PwJsonAttachment<'a> {
        name: &'a str,
        content_type: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<&'a str>,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct PwJsonError {
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        stack: Option<String>,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct PwJsonTestResult<'a> {
        worker_index: usize,
        parallel_index: usize,
        status: String,
        duration: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<PwJsonError>,
        errors: Vec<PwJsonError>,
        stdout: Vec<serde_json::Value>,
        stderr: Vec<serde_json::Value>,
        retry: usize,
        start_time: String,
        attachments: Vec<PwJsonAttachment<'a>>,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct PwJsonTest<'a> {
        timeout: u64,
        annotations: Vec<serde_json::Value>,
        expected_status: &'static str,
        project_id: String,
        project_name: String,
        results: Vec<PwJsonTestResult<'a>>,
        status: &'static str,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct PwJsonSpec<'a> {
        title: String,
        ok: bool,
        tags: Vec<String>,
        tests: Vec<PwJsonTest<'a>>,
        id: String,
        file: String,
        line: u32,
        column: u32,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct PwJsonSuite<'a> {
        title: String,
        file: String,
        column: u32,
        line: u32,
        specs: Vec<PwJsonSpec<'a>>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        suites: Vec<PwJsonSuite<'a>>,
    }

    fn insert_into_suite<'a>(
        suite: &mut PwJsonSuite<'a>,
        describe_path: &[String],
        spec: PwJsonSpec<'a>,
    ) {
        if describe_path.is_empty() {
            if let Some(existing) = suite.specs.iter_mut().find(|s| {
                s.id == spec.id && s.line == spec.line && s.title == spec.title
            }) {
                existing.ok = existing.ok && spec.ok;
                existing.tests.extend(spec.tests);
            } else {
                suite.specs.push(spec);
            }
            return;
        }
        let head = &describe_path[0];
        if let Some(child) = suite.suites.iter_mut().find(|s| s.title == *head) {
            insert_into_suite(child, &describe_path[1..], spec);
        } else {
            let mut child = PwJsonSuite {
                title: head.clone(),
                file: suite.file.clone(),
                column: 0,
                line: 0,
                specs: Vec::new(),
                suites: Vec::new(),
            };
            insert_into_suite(&mut child, &describe_path[1..], spec);
            suite.suites.push(child);
        }
    }

    fn stable_hex_id(input: &str) -> String {
        // Deterministic 16-hex-char FNV-1a 64-bit digest.
        let mut h: u64 = 0xcbf29ce484222325;
        for b in input.as_bytes() {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x100000001b3);
        }
        format!("{h:016x}")
    }

    fn normalize_result_status(r: &TestResultEvent) -> String {
        if r.status == "failed" {
            if let Some(ref msg) = r.error_message {
                if msg.starts_with("Test timeout of ")
                    || msg.starts_with("\"beforeAll\" hook timeout of ")
                    || msg.starts_with("\"afterAll\" hook timeout of ")
                    || msg.starts_with("\"beforeEach\" hook timeout of ")
                    || msg.starts_with("\"afterEach\" hook timeout of ")
                {
                    return "timedOut".to_string();
                }
            }
        }
        r.status.clone()
    }

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let start_secs = now_ms.saturating_sub(elapsed_ms) / 1000;
    let start_iso = format_unix_secs_iso8601(start_secs);

    let mut file_order: Vec<String> = Vec::new();
    let mut file_suites: BTreeMap<String, PwJsonSuite<'_>> = BTreeMap::new();
    let mut expected_count = 0usize;
    let mut skipped_count = 0usize;
    let mut unexpected_count = 0usize;
    let mut flaky_count = 0usize;

    for r in results {
        let rel_file = Path::new(&r.file)
            .strip_prefix(list_base)
            .or_else(|_| Path::new(&r.file).strip_prefix(cwd))
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| r.file.replace('\\', "/"));

        if !file_suites.contains_key(&rel_file) {
            file_order.push(rel_file.clone());
            file_suites.insert(
                rel_file.clone(),
                PwJsonSuite {
                    title: rel_file.clone(),
                    file: rel_file.clone(),
                    column: 0,
                    line: 0,
                    specs: Vec::new(),
                    suites: Vec::new(),
                },
            );
        }

        let res_status = normalize_result_status(r);
        let (test_status, ok, expected_status) = match res_status.as_str() {
            "passed" if r.retry > 0 => {
                flaky_count += 1;
                ("flaky", true, "passed")
            }
            "passed" => {
                expected_count += 1;
                ("expected", true, "passed")
            }
            "skipped" => {
                skipped_count += 1;
                ("skipped", true, "skipped")
            }
            _ => {
                unexpected_count += 1;
                ("unexpected", false, "passed")
            }
        };

        let make_pw_error = |m: &String| {
            let has_stack = m.contains("\n    at ");
            PwJsonError {
                message: m.clone(),
                stack: has_stack.then(|| m.clone()),
            }
        };
        let errors: Vec<PwJsonError> = r
            .error_message
            .as_ref()
            .map(|m| vec![make_pw_error(m)])
            .unwrap_or_default();
        let error = r.error_message.as_ref().map(make_pw_error);
        let attachments: Vec<PwJsonAttachment<'_>> = r
            .attachments
            .iter()
            .map(|a| PwJsonAttachment {
                name: a.name.as_str(),
                content_type: a.content_type.as_str(),
                path: a.path.as_deref(),
            })
            .collect();

        // Derive describe path from `title_path`: strip leading filename (if present) and trailing test title.
        let mut path_parts: &[String] = &r.title_path;
        if path_parts.first().is_some_and(|first| {
            first == &rel_file
                || Path::new(first).file_name() == Path::new(&rel_file).file_name()
        }) {
            path_parts = &path_parts[1..];
        }
        let describe_path = if path_parts.len() > 1 {
            &path_parts[..path_parts.len() - 1]
        } else {
            &[]
        };

        // Spec ID is stable across projects so multi-project results group under one spec.
        let spec_id = format!(
            "{}-{}",
            stable_hex_id(&rel_file),
            stable_hex_id(&format!("{}::{}", describe_path.join("\0"), r.title))
        );

        let spec = PwJsonSpec {
            title: r.title.clone(),
            ok,
            tags: Vec::new(),
            tests: vec![PwJsonTest {
                timeout: 30_000,
                annotations: Vec::new(),
                expected_status,
                project_id: r.project_name.clone(),
                project_name: r.project_name.clone(),
                results: vec![PwJsonTestResult {
                    worker_index: 0,
                    parallel_index: 0,
                    status: res_status,
                    duration: r.duration_ms,
                    error,
                    errors,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    retry: r.retry,
                    start_time: start_iso.clone(),
                    attachments,
                }],
                status: test_status,
            }],
            id: spec_id,
            file: rel_file.clone(),
            line: r.line,
            column: 1,
        };

        if let Some(suite) = file_suites.get_mut(&rel_file) {
            insert_into_suite(suite, describe_path, spec);
        }
    }

    let suites: Vec<PwJsonSuite<'_>> = file_order
        .into_iter()
        .filter_map(|k| file_suites.remove(&k))
        .collect();

    let mut stats = serde_json::json!({
        "startTime": start_iso,
        "duration": elapsed_ms,
        "expected": expected_count,
        "skipped": skipped_count,
        "unexpected": unexpected_count,
        "flaky": flaky_count,
    });
    if let Some(rss) = total_rss_mb {
        stats["daemonTotalRssMb"] = serde_json::json!(rss);
    }

    let report = serde_json::json!({
        "config": {
            "rootDir": list_base.to_string_lossy(),
            "version": env!("CARGO_PKG_VERSION"),
            "metadata": metadata,
        },
        "suites": suites,
        "errors": [],
        "stats": stats,
    });
    Ok(serde_json::to_string_pretty(&report)?)
}

/// Parses either a PlayRight legacy JSON report (`{ tests: [...] }`), a Playwright JSON report
/// (`{ suites: [...] }`), or a bare JSON array of `TestResultEvent`s.
pub(crate) fn parse_test_result_events_from_value(
    val: &serde_json::Value,
) -> Option<Vec<TestResultEvent>> {
    fn collect_pw_suites(
        suite: &serde_json::Value,
        parent_titles: &[String],
        out: &mut Vec<TestResultEvent>,
    ) {
        let suite_title = suite
            .get("title")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let suite_file = suite
            .get("file")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let mut next_titles = parent_titles.to_vec();
        if !suite_title.is_empty() && suite_title != suite_file {
            next_titles.push(suite_title.to_string());
        }
        if let Some(specs) = suite.get("specs").and_then(serde_json::Value::as_array) {
            for spec in specs {
                let spec_title = spec
                    .get("title")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let spec_file = spec
                    .get("file")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(suite_file)
                    .to_string();
                let line = spec
                    .get("line")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as u32;
                let mut full_title_path = next_titles.clone();
                if !spec_title.is_empty() {
                    full_title_path.push(spec_title.clone());
                }
                if let Some(tests) = spec.get("tests").and_then(serde_json::Value::as_array) {
                    for t in tests {
                        let project_name = t
                            .get("projectName")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let results = t.get("results").and_then(serde_json::Value::as_array);
                        let last_res = results.and_then(|arr| arr.last());
                        let raw_status = last_res
                            .and_then(|r| r.get("status"))
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("skipped");
                        let status = match raw_status {
                            "timedOut" => "failed".to_string(),
                            other => other.to_string(),
                        };
                        let retry = last_res
                            .and_then(|r| r.get("retry"))
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0) as usize;
                        let duration_ms = last_res
                            .and_then(|r| r.get("duration"))
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0);
                        let error_message = last_res.and_then(|r| {
                            r.get("error")
                                .and_then(|e| e.get("message"))
                                .and_then(serde_json::Value::as_str)
                                .or_else(|| {
                                    r.get("errors")
                                        .and_then(serde_json::Value::as_array)
                                        .and_then(|errs| errs.first())
                                        .and_then(|e| e.get("message"))
                                        .and_then(serde_json::Value::as_str)
                                })
                                .map(ToString::to_string)
                        });
                        let attachments = last_res
                            .and_then(|r| r.get("attachments"))
                            .and_then(serde_json::Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|a| {
                                        serde_json::from_value::<TestAttachmentMeta>(a.clone()).ok()
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        out.push(TestResultEvent {
                            event_type: "test_result".to_string(),
                            file: spec_file.clone(),
                            line,
                            title: spec_title.clone(),
                            title_path: full_title_path.clone(),
                            project_name,
                            engine: String::new(),
                            status,
                            retry,
                            duration_ms,
                            error_message,
                            error_location: None,
                            locator: None,
                            expected: None,
                            actual: None,
                            near_matches: None,
                            heal_suggestions: Vec::new(),
                            failure_som_path: None,
                            diff_paths: None,
                            telemetry_events: Vec::new(),
                            attachments,
                            repeat_each_index: 0,
                            diagnosis: None,
                            visited_routes: Vec::new(),
                        });
                    }
                }
            }
        }
        if let Some(children) = suite.get("suites").and_then(serde_json::Value::as_array) {
            for child in children {
                collect_pw_suites(child, &next_titles, out);
            }
        }
    }

    if let Some(tests) = val.get("tests") {
        if let Ok(parsed) = serde_json::from_value::<Vec<TestResultEvent>>(tests.clone()) {
            return Some(parsed);
        }
    }
    if let Some(suites) = val.get("suites").and_then(serde_json::Value::as_array) {
        let mut out = Vec::new();
        for s in suites {
            collect_pw_suites(s, &[], &mut out);
        }
        return Some(out);
    }
    if val.is_array() {
        if let Ok(parsed) = serde_json::from_value::<Vec<TestResultEvent>>(val.clone()) {
            return Some(parsed);
        }
    }
    None
}

fn format_unix_secs_iso8601(secs: u64) -> String {
    // Civil date from days since Unix epoch (Howard Hinnant algorithm).
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}.000Z")
}

impl TestResultEvent {
    #[allow(non_snake_case)]
    fn titlePath_str(&self) -> String {
        if self.title_path.is_empty() {
            self.title.clone()
        } else {
            self.title_path.join(" > ")
        }
    }

    /// ` (repeat #N)` for every repetition but the first, so that the reports tell them apart.
    fn repeat_suffix(&self) -> String {
        match self.repeat_each_index {
            0 => String::new(),
            n => format!(" (repeat #{n})"),
        }
    }
}

use crate::util::{encode_base64, strip_ansi};

fn xml_escape(s: &str) -> String {
    strip_ansi(s)
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(name: &str, deps: &[&str]) -> LoadedProjectMeta {
        LoadedProjectMeta {
            name: name.to_string(),
            r#use: serde_json::Value::Null,
            dependencies: deps.iter().map(|d| d.to_string()).collect(),
            teardown: None,
            retries: None,
            timeout: None,
            test_dir: None,
            output_dir: None,
            repeat_each: None,
            fully_parallel: None,
        }
    }

    fn names(projects: &[(usize, LoadedProjectMeta)]) -> Vec<&str> {
        projects.iter().map(|(_, p)| p.name.as_str()).collect()
    }

    #[test]
    fn projects_run_after_their_dependencies() {
        let all = [project("app", &["setup"]), project("setup", &["seed"]), project("seed", &[]), project("other", &[])];
        let ordered = order_projects(&all, None).unwrap();
        let pos = |n: &str| names(&ordered).iter().position(|x| *x == n).unwrap();
        assert!(pos("seed") < pos("setup") && pos("setup") < pos("app"), "{:?}", names(&ordered));
        assert_eq!(ordered.len(), 4);
        // Selecting one project keeps what it needs, transitively, and nothing else.
        assert_eq!(names(&order_projects(&all, Some("app")).unwrap()), ["seed", "setup", "app"]);
        assert_eq!(names(&order_projects(&all, Some("other")).unwrap()), ["other"]);
    }

    #[test]
    fn only_projects_with_selected_tests_bring_in_their_dependencies() {
        // seed <- setup <- app <- extra
        let deps = |d: &[&str]| d.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let (seed, setup, app, extra) = (deps(&[]), deps(&["seed"]), deps(&["setup"]), deps(&["app"]));
        let whole = |selects: [bool; 4]| {
            let mut v: Vec<String> = dependencies_to_run_whole([
                ("seed", seed.as_slice(), selects[0]),
                ("setup", setup.as_slice(), selects[1]),
                ("app", app.as_slice(), selects[2]),
                ("extra", extra.as_slice(), selects[3]),
            ])
            .into_iter()
            .collect();
            v.sort();
            v
        };
        assert!(whole([true, false, false, false]).is_empty());
        assert!(whole([false; 4]).is_empty());
        assert_eq!(whole([false, false, true, false]), ["seed", "setup"]);
        assert_eq!(whole([false, false, false, true]), ["app", "seed", "setup"]);
        assert_eq!(whole([false, true, false, false]), ["seed"]);
    }

    fn failed_result(file: &str, line: u32, at: Option<&str>, msg: &str) -> TestResultEvent {
        TestResultEvent {
            event_type: "test_result".to_string(),
            file: file.to_string(),
            line,
            title: "b2 fails".to_string(),
            title_path: vec!["b2 fails".to_string()],
            project_name: "chromium".to_string(),
            engine: "chromium".to_string(),
            status: "failed".to_string(),
            retry: 0,
            duration_ms: 5,
            error_message: Some(msg.to_string()),
            error_location: at.map(str::to_string),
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
    fn github_annotation_points_at_the_failing_statement() {
        let r = failed_result(
            "/repo/crash-specs/b.spec.ts",
            7,
            Some("/repo/crash-specs/b.spec.ts:8:13"),
            "\x1b[31mexpect(received).toBe(expected)\x1b[39m\n\nExpected: 3\nReceived: 2",
        );
        assert_eq!(
            github_annotation(&r, Path::new("/repo")).unwrap(),
            "::error file=crash-specs/b.spec.ts,line=8,col=13,title=[chromium] › crash-specs/b.spec.ts%3A7 › b2 fails\
             ::expect(received).toBe(expected)%0A%0AExpected: 3%0AReceived: 2"
        );
    }

    #[test]
    fn github_annotation_falls_back_to_the_test_line_and_escapes_properties() {
        let mut r = failed_result("/repo/a, b.spec.ts", 4, None, "100% broken\r\n");
        r.title_path = vec!["suite: x".to_string(), "t, y".to_string()];
        assert_eq!(
            github_annotation(&r, Path::new("/repo")).unwrap(),
            "::error file=a%2C b.spec.ts,line=4,title=[chromium] › a%2C b.spec.ts%3A4 › suite%3A x › t%2C y\
             ::100%25 broken%0D%0A"
        );
    }

    #[test]
    fn github_annotation_only_for_failures() {
        let mut r = failed_result("/repo/a.spec.ts", 1, None, "x");
        r.status = "passed".to_string();
        assert!(github_annotation(&r, Path::new("/repo")).is_none());
        r.status = "skipped".to_string();
        assert!(github_annotation(&r, Path::new("/repo")).is_none());
    }

    #[test]
    fn github_reporter_keeps_the_terminal_output() {
        let names = |cli: Option<&str>, cfg: Option<&serde_json::Value>| -> Vec<String> {
            choose_reporters(cli, cfg, Path::new("/p"), Path::new("/p"), |_: &str| None)
                .into_iter()
                .map(|r| r.name)
                .collect()
        };
        let cfg = serde_json::json!([["github"]]);
        assert_eq!(names(None, Some(&cfg)), ["terminal", "github"]);
        assert_eq!(names(Some("github"), None), ["terminal", "github"]);
        let both = serde_json::json!([["list"], ["github"]]);
        assert_eq!(names(None, Some(&both)), ["list", "github"]);
        assert_eq!(names(Some("list,github"), None), ["list", "github"]);
        let with_json = serde_json::json!([["github"], ["json"]]);
        assert_eq!(names(None, Some(&with_json)), ["terminal", "github", "json"]);
        assert_eq!(names(Some("list"), None), ["list"]);
    }

    #[test]
    fn github_flaky_and_slow_annotations() {
        let base = Path::new("/repo");
        let mut flaky = failed_result("/repo/a, b.spec.ts", 12, None, "");
        flaky.status = "passed".to_string();
        flaky.retry = 2;
        flaky.duration_ms = 1_500;
        flaky.title_path = vec!["suite: s".to_string(), "flaky, test".to_string()];
        flaky.error_message = None;
        assert_eq!(
            github_flaky_annotation(&flaky, base).unwrap(),
            "::warning file=a%2C b.spec.ts,line=12,title=[chromium] › a%2C b.spec.ts%3A12 › suite%3A s › flaky%2C test\
             ::Flaky test: passed on retry #2 (1.5s)"
        );

        let mut clean = flaky.clone();
        clean.retry = 0;
        assert!(github_flaky_annotation(&clean, base).is_none());

        let mut slow1 = clean.clone();
        slow1.file = "/repo/slow1.spec.ts".to_string();
        slow1.line = 5;
        slow1.title_path = vec!["slow one".to_string()];
        slow1.duration_ms = 2_500;

        let mut slow2 = clean.clone();
        slow2.file = "/repo/slow2.spec.ts".to_string();
        slow2.line = 9;
        slow2.title_path = vec!["slow two".to_string()];
        slow2.duration_ms = 4_000;

        let mut fast = clean.clone();
        fast.duration_ms = 50;

        let mut skipped = clean.clone();
        skipped.status = "skipped".to_string();
        skipped.duration_ms = 9_999;

        let all = [slow1, fast, slow2, skipped, flaky];
        let cfg = ReportSlowTestsConfig { max: 2, threshold_ms: 1_000 };
        let notices = github_slow_annotations(&all, base, Some(&cfg));
        assert_eq!(notices.len(), 2);
        // Slowest first, capped at `max = 2`.
        assert_eq!(
            notices[0],
            "::notice file=slow2.spec.ts,line=9,title=[chromium] › slow2.spec.ts%3A9 › slow two::Slow test took 4.0s (threshold 1.0s)"
        );
        assert_eq!(
            notices[1],
            "::notice file=slow1.spec.ts,line=5,title=[chromium] › slow1.spec.ts%3A5 › slow one::Slow test took 2.5s (threshold 1.0s)"
        );

        // `max: 0` means unlimited (reports all 3 tests > 1000ms: slow2, slow1, flaky).
        let unlimited = ReportSlowTestsConfig { max: 0, threshold_ms: 1_000 };
        assert_eq!(github_slow_annotations(&all, base, Some(&unlimited)).len(), 3);

        // `None` (`reportSlowTests: null`) disables slow notices.
        assert!(github_slow_annotations(&all, base, None).is_empty());

        // Combined `github_annotations` emits ::error, then ::warning, then ::notice.
        let mut failing = failed_result("/repo/fail.spec.ts", 3, None, "boom");
        failing.duration_ms = 10;
        let combined = github_annotations(&[all[0].clone(), failing, all[4].clone()], base, Some(&cfg));
        assert_eq!(combined.len(), 4);
        assert!(combined[0].starts_with("::error "));
        assert!(combined[1].starts_with("::warning "));
        assert!(combined[2].starts_with("::notice "));
        assert!(combined[3].starts_with("::notice "));
    }

    #[test]
    fn report_slow_tests_config_deserialization() {
        let omitted: LoadedConfigMeta = serde_json::from_str("{}").unwrap();
        assert_eq!(
            omitted.slow_tests_config(),
            Some(ReportSlowTestsConfig { max: 5, threshold_ms: 300_000 })
        );

        let disabled: LoadedConfigMeta = serde_json::from_str(r#"{"reportSlowTests": null}"#).unwrap();
        assert_eq!(disabled.slow_tests_config(), None);

        let custom: LoadedConfigMeta =
            serde_json::from_str(r#"{"reportSlowTests": {"max": 3, "threshold": 500}}"#).unwrap();
        assert_eq!(
            custom.slow_tests_config(),
            Some(ReportSlowTestsConfig { max: 3, threshold_ms: 500 })
        );

        let partial: LoadedConfigMeta =
            serde_json::from_str(r#"{"reportSlowTests": {"threshold": 250}}"#).unwrap();
        assert_eq!(
            partial.slow_tests_config(),
            Some(ReportSlowTestsConfig { max: 5, threshold_ms: 250 })
        );
    }

    #[test]
    fn issue_71_config_options_deserialization() {
        let meta: LoadedConfigMeta = serde_json::from_str(
            r#"{
                "snapshotDir": "__snaps__",
                "snapshotPathTemplate": "{snapshotDir}/{testFilePath}/{arg}{ext}",
                "preserveOutput": "failures-only",
                "metadata": { "env": "staging", "build": 42 },
                "captureGitInfo": { "commit": true, "diff": false },
                "tsconfig": "./tsconfig.e2e.json"
            }"#,
        )
        .unwrap();
        assert_eq!(meta.snapshot_dir.as_deref(), Some("__snaps__"));
        assert_eq!(
            meta.snapshot_path_template.as_deref(),
            Some("{snapshotDir}/{testFilePath}/{arg}{ext}")
        );
        assert_eq!(meta.preserve_output, Some(PreserveOutput::FailuresOnly));
        let md = meta.metadata.as_ref().unwrap();
        assert_eq!(md.get("env"), Some(&serde_json::json!("staging")));
        assert_eq!(md.get("build"), Some(&serde_json::json!(42)));
        assert_eq!(
            meta.capture_git_info,
            Some(CaptureGitInfoConfig { commit: Some(true), diff: Some(false) })
        );
        assert_eq!(meta.tsconfig.as_deref(), Some("./tsconfig.e2e.json"));

        let always: LoadedConfigMeta = serde_json::from_str(r#"{"preserveOutput": "always"}"#).unwrap();
        assert_eq!(always.preserve_output, Some(PreserveOutput::Always));
        let never: LoadedConfigMeta = serde_json::from_str(r#"{"preserveOutput": "never"}"#).unwrap();
        assert_eq!(never.preserve_output, Some(PreserveOutput::Never));
        let invalid: Result<LoadedConfigMeta, _> =
            serde_json::from_str(r#"{"preserveOutput": "bogus"}"#);
        assert!(invalid.is_err());
    }

    #[test]
    fn list_reporter_formats_lines_like_playwright() {
        let base = Path::new("/repo");
        let mut r = failed_result("/repo/e2e/login.spec.ts", 12, None, "nope");
        r.title_path = vec!["auth".to_string(), "logs in".to_string()];
        r.duration_ms = 142;
        assert_eq!(
            format_list_line(1, &r, base),
            "  ✘  1 [chromium] › e2e/login.spec.ts:12 › auth › logs in (142ms)"
        );

        r.status = "passed".to_string();
        r.retry = 1;
        r.repeat_each_index = 2;
        r.duration_ms = 1_250;
        assert_eq!(
            format_list_line(2, &r, base),
            "  ✓  2 [chromium] › e2e/login.spec.ts:12 › auth › logs in (repeat #2) (retry #1) (1.2s)"
        );

        r.status = "skipped".to_string();
        r.retry = 0;
        r.repeat_each_index = 0;
        assert_eq!(
            format_list_line(3, &r, base),
            "  -  3 [chromium] › e2e/login.spec.ts:12 › auth › logs in"
        );
    }

    #[test]
    fn machine_reporters_resolve_their_output_file_like_playwright() {
        let cfg_dir = Path::new("/proj/conf");
        let cwd = Path::new("/proj");
        let no_env = |_: &str| None;
        let cfg = serde_json::json!([
            ["list"],
            ["json", { "outputFile": "out/results.json" }],
            ["junit", { "outputFile": "/abs/junit.xml" }]
        ]);
        let chosen = choose_reporters(None, Some(&cfg), cfg_dir, cwd, no_env);
        let files: Vec<(&str, Option<&Path>)> =
            chosen.iter().map(|r| (r.name.as_str(), r.output_file.as_deref())).collect();
        assert_eq!(
            files,
            [
                ("list", None),
                ("json", Some(Path::new("/proj/conf/out/results.json"))),
                ("junit", Some(Path::new("/abs/junit.xml"))),
            ]
        );
        assert!(chosen.iter().all(|r| !r.writes_to_stdout()));

        // Without `outputFile`, the environment variable names the file, relative to the cwd;
        // `outputFile` wins over it.
        let env = |k: &str| match k {
            "PLAYWRIGHT_JSON_OUTPUT_NAME" => Some("env.json".to_string()),
            "PLAYWRIGHT_JUNIT_OUTPUT_NAME" => Some(String::new()),
            _ => None,
        };
        let chosen = choose_reporters(Some("json"), None, cfg_dir, cwd, env);
        assert_eq!(chosen[0].output_file.as_deref(), Some(Path::new("/proj/env.json")));
        let chosen = choose_reporters(None, Some(&cfg), cfg_dir, cwd, env);
        assert_eq!(chosen[1].output_file.as_deref(), Some(Path::new("/proj/conf/out/results.json")));

        // With neither (an empty variable counts as unset), the report goes to stdout.
        let chosen = choose_reporters(Some("junit"), None, cfg_dir, cwd, env);
        assert_eq!(chosen[0].output_file, None);
        assert!(chosen[0].writes_to_stdout());
        let chosen = choose_reporters(None, Some(&serde_json::json!("json")), cfg_dir, cwd, no_env);
        assert!(chosen[0].writes_to_stdout());
        // Only machine reports occupy stdout.
        assert!(!choose_reporters(Some("list"), None, cfg_dir, cwd, no_env)[0].writes_to_stdout());
        assert!(!choose_reporters(Some("blob"), None, cfg_dir, cwd, no_env)[0].writes_to_stdout());
    }

    #[test]
    fn blob_reporter_resolves_options_env_and_shard_paths() {
        let cfg_dir = Path::new("/proj/conf");
        let cwd = Path::new("/proj");
        let no_env = |_: &str| None;

        // Default unsharded & sharded paths.
        let chosen = choose_reporters(Some("blob"), None, cfg_dir, cwd, no_env);
        assert_eq!(chosen.len(), 1);
        assert_eq!(chosen[0].name, "blob");
        assert_eq!(chosen[0].blob_output_path(cwd, None), Path::new("/proj/blob-report/report.zip"));
        assert_eq!(
            chosen[0].blob_output_path(cwd, Some(ShardSpec { current: 2, total: 3 })),
            Path::new("/proj/blob-report/report-2.zip")
        );

        // Config `outputDir` and `fileName` (relative to config_dir).
        let cfg = serde_json::json!([["blob", { "outputDir": "my-blobs", "fileName": "custom.zip" }]]);
        let chosen = choose_reporters(None, Some(&cfg), cfg_dir, cwd, no_env);
        assert_eq!(
            chosen[0].blob_output_path(cwd, Some(ShardSpec { current: 1, total: 2 })),
            Path::new("/proj/conf/my-blobs/custom.zip")
        );

        // Config `outputFile` takes precedence over `outputDir` and `fileName`.
        let cfg_file = serde_json::json!([["blob", { "outputDir": "ignored", "outputFile": "out/exact.zip" }]]);
        let chosen = choose_reporters(None, Some(&cfg_file), cfg_dir, cwd, no_env);
        assert_eq!(
            chosen[0].blob_output_path(cwd, Some(ShardSpec { current: 1, total: 2 })),
            Path::new("/proj/conf/out/exact.zip")
        );

        // Env vars relative to cwd.
        let env = |k: &str| match k {
            "PLAYWRIGHT_BLOB_OUTPUT_DIR" => Some("env-blobs".to_string()),
            "PLAYWRIGHT_BLOB_OUTPUT_NAME" => Some("shard-x.zip".to_string()),
            _ => None,
        };
        let chosen = choose_reporters(Some("blob"), None, cfg_dir, cwd, env);
        assert_eq!(chosen[0].blob_output_path(cwd, None), Path::new("/proj/env-blobs/shard-x.zip"));

        let env_file = |k: &str| match k {
            "PLAYWRIGHT_BLOB_OUTPUT_FILE" => Some("env/full.zip".to_string()),
            "PLAYWRIGHT_BLOB_OUTPUT_DIR" => Some("ignored".to_string()),
            _ => None,
        };
        let chosen = choose_reporters(Some("blob"), None, cfg_dir, cwd, env_file);
        assert_eq!(chosen[0].blob_output_path(cwd, None), Path::new("/proj/env/full.zip"));
    }

    #[test]
    fn html_reporter_is_selected_with_config_and_env_options() {
        let cfg_dir = Path::new("/proj/conf");
        let cwd = Path::new("/proj");
        let no_env = |_: &str| None;

        // `html` must no longer fall back to `terminal`.
        let chosen = choose_reporters(Some("html"), None, cfg_dir, cwd, no_env);
        assert_eq!(chosen.len(), 1);
        assert_eq!(chosen[0].name, "html");
        assert!(!chosen[0].writes_to_stdout());
        let opts = chosen[0].html_options.as_ref().unwrap();
        assert_eq!(opts.output_folder, Path::new("/proj/playwright-report"));
        assert_eq!(opts.open, crate::html_reporter::HtmlOpenMode::OnFailure);

        // Tuple config with custom options.
        let cfg = serde_json::json!([
            ["list"],
            ["html", { "outputFolder": "reports/e2e", "open": "never", "host": "127.0.0.1", "port": 9400 }]
        ]);
        let chosen = choose_reporters(None, Some(&cfg), cfg_dir, cwd, no_env);
        assert_eq!(chosen.len(), 2);
        assert_eq!(chosen[0].name, "list");
        assert_eq!(chosen[1].name, "html");
        let opts = chosen[1].html_options.as_ref().unwrap();
        assert_eq!(opts.output_folder, Path::new("/proj/conf/reports/e2e"));
        assert_eq!(opts.open, crate::html_reporter::HtmlOpenMode::Never);
        assert_eq!(opts.port, 9400);

        // PLAYWRIGHT_HTML_REPORT env var relative to cwd.
        let env = |k: &str| match k {
            "PLAYWRIGHT_HTML_REPORT" => Some("my-html-out".to_string()),
            _ => None,
        };
        let chosen = choose_reporters(Some("html"), None, cfg_dir, cwd, env);
        let opts = chosen[0].html_options.as_ref().unwrap();
        assert_eq!(opts.output_folder, Path::new("/proj/my-html-out"));
    }

    #[test]
    fn broken_project_graphs_are_refused() {
        let err = |projects: &[LoadedProjectMeta], only: Option<&str>| order_projects(projects, only).unwrap_err().to_string();
        assert!(err(&[project("a", &[]), project("a", &[])], None).contains("unique"));
        assert!(err(&[project("a", &["ghost"])], None).contains("unknown project 'ghost'"));
        assert!(err(&[project("a", &["b"]), project("b", &["a"])], None).contains("cycle"));
        assert!(err(&[project("a", &["a"])], None).contains("cycle"));
        assert!(err(&[project("a", &[])], Some("nope")).contains("not found"));
    }

    #[test]
    fn parse_shard_arg_validates_syntax_and_bounds() {
        assert_eq!(parse_shard_arg("1/1").unwrap(), ShardSpec { current: 1, total: 1 });
        assert_eq!(parse_shard_arg("2/5").unwrap(), ShardSpec { current: 2, total: 5 });
        assert_eq!(parse_shard_arg("5/5").unwrap(), ShardSpec { current: 5, total: 5 });

        for bad in [
            "",
            "1",
            "1/",
            "/3",
            "1/2/3",
            "a/b",
            "1.5/3",
            "-1/3",
            "1/-3",
            "+1/3",
            " 1/3",
            "0/3",
            "4/3",
            "1/0",
            "0/0",
        ] {
            assert!(parse_shard_arg(bad).is_err(), "expected '{bad}' to be rejected");
        }
    }

    #[test]
    fn parse_shard_config_validates_json_shape_and_bounds() {
        assert_eq!(parse_shard_config(&serde_json::Value::Null).unwrap(), None);
        assert_eq!(
            parse_shard_config(&serde_json::json!({ "current": 2, "total": 4 })).unwrap(),
            Some(ShardSpec { current: 2, total: 4 })
        );
        for bad in [
            serde_json::json!("1/3"),
            serde_json::json!(1),
            serde_json::json!({}),
            serde_json::json!({ "current": 1 }),
            serde_json::json!({ "total": 3 }),
            serde_json::json!({ "current": 0, "total": 3 }),
            serde_json::json!({ "current": 4, "total": 3 }),
            serde_json::json!({ "current": 1, "total": 0 }),
            serde_json::json!({ "current": -1, "total": 3 }),
            serde_json::json!({ "current": 1.5, "total": 3 }),
            serde_json::json!({ "current": "1", "total": "3" }),
        ] {
            assert!(parse_shard_config(&bad).is_err(), "expected {bad} to be rejected");
        }
    }

    #[test]
    fn shard_range_partitions_deterministically_and_evenly() {
        for total in 1..=6 {
            for len in 0..=12 {
                let mut seen = Vec::new();
                let mut sizes = Vec::new();
                for current in 1..=total {
                    let r = ShardSpec::new(current, total).unwrap().range(len);
                    sizes.push(r.len());
                    seen.extend(r);
                }
                let expected: Vec<usize> = (0..len).collect();
                assert_eq!(seen, expected, "total={total} len={len}");
                let min = *sizes.iter().min().unwrap();
                let max = *sizes.iter().max().unwrap();
                assert!(max - min <= 1, "unbalanced sizes {sizes:?} for total={total} len={len}");
            }
        }
    }

    #[test]
    fn apply_shard_balances_across_projects_and_defers_dependencies() {
        let mk = |name: &str, deps: &[&str], files: &[&str]| ProjectRun {
            project_index: None,
            repeat_each: None,
            name: Some(name.to_string()),
            r#use: None,
            dependencies: deps.iter().map(|s| s.to_string()).collect(),
            teardown: None,
            teardown_for: Vec::new(),
            is_teardown: false,
            retries: None,
            timeout: None,
            test_dir: None,
            output_dir: None,
            files: files.iter().map(|s| s.to_string()).collect(),
            all_files: files.iter().map(|s| s.to_string()).collect(),
            unfiltered: false,
            fully_parallel: false,
            matrix_cell: None,
            engine_override: None,
        };

        // Two independent projects with 1 file each across 2 shards: each shard gets 1 project.
        let mut p1 = vec![mk("a", &[], &["1.spec.ts"]), mk("b", &[], &["2.spec.ts"])];
        let emptied1 = apply_shard(&mut p1, ShardSpec { current: 1, total: 2 });
        assert_eq!(p1[0].files, ["1.spec.ts"]);
        assert!(p1[1].files.is_empty());
        assert!(emptied1.contains("b"));

        let mut p2 = vec![mk("a", &[], &["1.spec.ts"]), mk("b", &[], &["2.spec.ts"])];
        let emptied2 = apply_shard(&mut p2, ShardSpec { current: 2, total: 2 });
        assert!(p2[0].files.is_empty());
        assert_eq!(p2[1].files, ["2.spec.ts"]);
        assert!(emptied2.contains("a"));

        // Dependency project is cleared by apply_shard so dependency closure restores it whole
        // only when its dependent has files on this shard.
        let mut dep_runs = vec![
            mk("setup", &[], &["auth.setup.ts"]),
            mk("app", &["setup"], &["b.spec.ts", "a.spec.ts"]),
        ];
        apply_shard(&mut dep_runs, ShardSpec { current: 1, total: 2 });
        assert!(dep_runs[0].files.is_empty());
        assert_eq!(dep_runs[1].files, ["a.spec.ts"]);

        let mut dep_empty = vec![
            mk("setup", &[], &["auth.setup.ts"]),
            mk("app", &["setup"], &["b.spec.ts", "a.spec.ts"]),
        ];
        apply_shard(&mut dep_empty, ShardSpec { current: 3, total: 3 });
        assert!(dep_empty.iter().all(|p| p.files.is_empty()));
    }

    #[tokio::test]
    async fn read_lease_reply_respects_global_timeout_deadline() {
        // Hanging server during initial startup hits the global deadline.
        let (mut client, _server) = UnixStream::pair().unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(25);
        let err = match read_lease_reply(
            &mut client,
            Some(deadline),
            "global timeout reached while starting webServer",
            "webServer manager disconnected during startup",
        )
        .await
        {
            Err(err) => err,
            Ok(_) => panic!("expected global timeout error"),
        };
        assert!(
            err.to_string().contains("global timeout reached while starting webServer"),
            "unexpected error: {err}"
        );

        // Ready reply before deadline succeeds.
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let addr = Address {
            origin: "http://127.0.0.1:4321".to_string(),
            port: 4321,
            dynamic: false,
            managed: true,
            captured_env: Default::default(),
        };
        write_frame(&mut server, MsgPack, &Reply::Ready(addr)).await.unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let reply = read_lease_reply(&mut client, Some(deadline), "timeout", "eof")
            .await
            .unwrap();
        match reply {
            Reply::Ready(got) => {
                assert_eq!(got.origin, "http://127.0.0.1:4321");
                assert_eq!(got.port, 4321);
            }
            Reply::Failed(e) => panic!("expected Reply::Ready, got Failed({e})"),
            Reply::Queued => panic!("expected Reply::Ready, got Queued"),
        }

        // Disconnected server reports the startup EOF message.
        let (mut client, server) = UnixStream::pair().unwrap();
        drop(server);
        let err = match read_lease_reply(&mut client, None, "timeout", "disconnected during startup").await {
            Err(err) => err,
            Ok(_) => panic!("expected EOF error"),
        };
        assert!(err.to_string().contains("disconnected during startup"), "unexpected error: {err}");
    }

    #[test]
    fn selected_files_per_project_scopes_dependency_closure() {
        let mut map = HashMap::new();
        // Project "smoke" has a matching file; project "full" has none (filtered out by project grep).
        map.insert(2, Some(HashSet::from(["a.spec.ts".to_string()])));
        map.insert(3, Some(HashSet::new()));
        let selected = SelectedFiles::PerProject(map);

        let projects: Vec<(&str, Vec<String>, Vec<&str>)> = vec![
            ("setup-a", vec![], vec!["a.setup.ts"]),
            ("setup-b", vec![], vec!["b.setup.ts"]),
            ("smoke", vec!["setup-a".to_string()], vec!["a.spec.ts"]),
            ("full", vec!["setup-b".to_string()], vec!["a.spec.ts"]),
        ];
        let needed = dependencies_to_run_whole(projects.iter().enumerate().map(|(index, (name, deps, files))| {
            let selects = match selected.for_project(index) {
                Some(sel) => files.iter().any(|f| sel.contains(*f)),
                None => !files.is_empty(),
            };
            (*name, deps.as_slice(), selects)
        }));
        assert!(needed.contains("setup-a"), "setup-a needed by smoke");
        assert!(!needed.contains("setup-b"), "setup-b must not be pulled in when full selects no tests");

        // Config loader flag defaults to false and deserializes true.
        let default_meta: LoadedConfigMeta = serde_json::from_str("{}").unwrap();
        assert!(!default_meta.has_project_grep);
        let with_grep: LoadedConfigMeta =
            serde_json::from_str(r#"{"__hasProjectGrep": true}"#).unwrap();
        assert!(with_grep.has_project_grep);
    }

    #[test]
    fn fully_parallel_config_and_execution_unit_merging() {
        let meta: LoadedConfigMeta = serde_json::from_str(
            r#"{
                "fullyParallel": true,
                "projects": [
                    { "name": "inherit" },
                    { "name": "serial", "fullyParallel": false }
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(meta.fully_parallel, Some(true));
        let projects = meta.projects.as_ref().unwrap();
        assert_eq!(projects[0].fully_parallel, None);
        assert_eq!(projects[1].fully_parallel, Some(false));

        let files = vec![
            "a.spec.ts".to_string(),
            "empty.spec.ts".to_string(),
            "serial.spec.ts".to_string(),
        ];
        let collected_set = HashSet::from(["a.spec.ts", "empty.spec.ts"]);
        let collected = vec![
            ExecutionUnit { file: "a.spec.ts".to_string(), test_ids: vec![1] },
            ExecutionUnit { file: "a.spec.ts".to_string(), test_ids: vec![2, 3] },
            ExecutionUnit { file: "a.spec.ts".to_string(), test_ids: vec![4] },
        ];
        let merged = merge_execution_units(&files, &collected_set, collected);
        assert_eq!(
            merged,
            vec![
                ExecutionUnit { file: "a.spec.ts".to_string(), test_ids: vec![1] },
                ExecutionUnit { file: "a.spec.ts".to_string(), test_ids: vec![2, 3] },
                ExecutionUnit { file: "a.spec.ts".to_string(), test_ids: vec![4] },
                ExecutionUnit { file: "serial.spec.ts".to_string(), test_ids: vec![] },
            ]
        );
    }

    #[test]
    fn debug_mode_forces_single_worker_zero_timeouts_and_pwdebug_env() {
        let mut opts = TestCmdOpts {
            targets: Vec::new(),
            config: None,
            workers: Some(4),
            grep: None,
            project: None,
            reporter: None,
            json: false,
            update_snapshots: false,
            retries: None,
            repeat_each: None,
            forbid_only: false,
            engine_override: None,
            timeout_ms: Some(30_000),
            output_dir: None,
            max_failures: None,
            global_timeout: Some(60_000),
            grep_invert: None,
            list: false,
            pass_with_no_tests: false,
            fail_on_flaky_tests: false,
            last_failed: false,
            only_changed: None,
            shard: None,
            debug: true,
            audit: Some("a11y,security".to_string()),
            quarantine: false,
            suppress_html_open: false,
            impacted: false,
            impact_base: None,
            impact_map: None,
            mock_mode: Some("replay".to_string()),
            mock_dir: Some(PathBuf::from(".playright/mocks")),
            matrix: None,
        };
        let mut env = HashMap::new();
        apply_debug_mode_overrides(&mut opts, &mut env);
        assert_eq!(opts.workers, Some(1));
        assert_eq!(opts.timeout_ms, Some(0));
        assert_eq!(opts.global_timeout, Some(0));
        assert_eq!(env.get("PWDEBUG").map(String::as_str), Some("1"));
        assert_eq!(env.get("PLAYRIGHT_HEADED").map(String::as_str), Some("1"));
        assert_eq!(
            env.get("PLAYRIGHT_AUDIT").map(String::as_str),
            Some("a11y,security")
        );
        assert_eq!(env.get("PLAYRIGHT_MOCK").map(String::as_str), Some("replay"));
        assert_eq!(
            env.get("PLAYRIGHT_MOCK_DIR").map(String::as_str),
            Some(".playright/mocks")
        );
        assert!(validate_audit_flag("a11y,perf,security").is_ok());
        assert!(validate_audit_flag("all").is_ok());
        assert!(validate_audit_flag("a1ly").is_err());
        assert!(validate_audit_flag("").is_err());
        assert!(validate_audit_flag(" , ").is_err());
    }

    #[test]
    fn parse_matrix_default_macos_and_linux_graceful_skip() {
        let mac = parse_matrix_spec("default", None, true, true).expect("default matrix on macOS");
        assert!(mac.warnings.is_empty());
        assert_eq!(mac.cells.len(), 8);
        let ids: Vec<&str> = mac.cells.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "desktop-light-chromium",
                "desktop-light-webkit",
                "desktop-dark-chromium",
                "desktop-dark-webkit",
                "mobile-light-chromium",
                "mobile-light-webkit",
                "mobile-dark-chromium",
                "mobile-dark-webkit",
            ]
        );
        assert_eq!(mac.cells[0].width, 1280);
        assert_eq!(mac.cells[0].height, 720);
        assert!(!mac.cells[0].is_mobile);
        assert_eq!(mac.cells[4].width, 390);
        assert_eq!(mac.cells[4].height, 844);
        assert!(mac.cells[4].is_mobile);
        assert!(mac.cells[4].has_touch);
        assert_eq!(mac.cells[4].device_scale_factor, 3);

        // Linux keeps both chromium and webkit, and gracefully skips ios-safari with a warning.
        let linux_ios = parse_matrix_spec("desktop x light x chromium,webkit,ios-safari", None, true, false)
            .expect("linux supports webkit and skips ios-safari");
        assert_eq!(linux_ios.cells.len(), 2);
        assert_eq!(linux_ios.warnings.len(), 1);
        assert!(linux_ios.warnings[0].contains("skipping ios-safari"));
        assert!(parse_matrix_spec("desktop x light x ios-safari", None, true, false).is_err());

        // Unsupported OS gracefully skips webkit with a warning and keeps the 4 chromium cells.
        let unsupported =
            parse_matrix_spec("default", None, false, false).expect("default matrix on unsupported OS");
        assert_eq!(unsupported.cells.len(), 4);
        assert!(unsupported.cells.iter().all(|c| c.engine == "chromium"));
        assert_eq!(unsupported.warnings.len(), 1);
        assert!(unsupported.warnings[0].contains("skipping webkit"));

        // Webkit-only matrix on unsupported OS fails cleanly with 0 runnable cells.
        let err = parse_matrix_spec("desktop x light x webkit", None, false, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("0 runnable cells"), "unexpected error: {err}");
    }

    #[test]
    fn parse_matrix_custom_cross_product_key_value_and_validation() {
        // Cross-product with presets, custom WxH, Unicode ×, and deduplication.
        let parsed = parse_matrix_spec(
            "desktop,tablet,1440x900,desktop × light,dark,no-preference × chromium",
            None,
            true,
            true,
        )
        .expect("custom cross product");
        assert_eq!(parsed.cells.len(), 9);
        assert_eq!(parsed.cells[3].viewport, "tablet");
        assert_eq!(parsed.cells[3].width, 768);
        assert_eq!(parsed.cells[3].height, 1024);
        assert!(parsed.cells[3].is_mobile);
        assert_eq!(parsed.cells[6].viewport, "1440x900");
        assert_eq!(parsed.cells[6].width, 1440);
        assert_eq!(parsed.cells[6].height, 900);
        assert!(!parsed.cells[6].is_mobile);
        assert_eq!(parsed.cells[8].id, "1440x900-no-preference-chromium");

        // Key=value syntax with custom mobile viewport.
        let kv = parse_matrix_spec(
            "viewport=375x667;theme=dark;engine=chromium",
            None,
            false,
            false,
        )
        .expect("key=value syntax");
        assert_eq!(kv.cells.len(), 1);
        assert_eq!(kv.cells[0].id, "375x667-dark-chromium");
        assert!(kv.cells[0].is_mobile);
        assert_eq!(kv.cells[0].device_scale_factor, 2);

        // --engine narrows default or engine-less matrix; conflicts with explicit mismatching engine.
        let narrowed = parse_matrix_spec("default", Some(EngineKind::Chromium), true, true)
            .expect("default narrowed by --engine");
        assert_eq!(narrowed.cells.len(), 4);
        assert!(narrowed.cells.iter().all(|c| c.engine == "chromium"));

        let conflict = parse_matrix_spec(
            "desktop x light x webkit",
            Some(EngineKind::Chromium),
            true,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(conflict.contains("conflicts with explicit engine axis"));

        // Invalid specs fail fast.
        assert!(parse_matrix_spec("", None, true, true).is_err());
        assert!(parse_matrix_spec("desktop,dark", None, true, true).is_err());
        assert!(parse_matrix_spec("50x50 x light", None, true, true).is_err());
        assert!(parse_matrix_spec("foo=bar", None, true, true).is_err());
    }

    #[test]
    fn expand_project_runs_for_matrix_preserves_dependencies_and_merges_use() {
        let cells = parse_matrix_spec("desktop,mobile x light,dark x chromium", None, true, true)
            .expect("4-cell matrix")
            .cells;
        let runs = vec![
            ProjectRun {
                project_index: None,
                repeat_each: None,
                name: Some("setup".to_string()),
                r#use: Some(serde_json::json!({ "baseURL": "http://localhost:3000" })),
                dependencies: Vec::new(),
                teardown: None,
                teardown_for: Vec::new(),
                is_teardown: false,
                retries: None,
                timeout: None,
                test_dir: None,
                output_dir: None,
                files: vec!["auth.setup.ts".to_string()],
                all_files: vec!["auth.setup.ts".to_string()],
                unfiltered: false,
                fully_parallel: false,
                matrix_cell: None,
                engine_override: None,
            },
            ProjectRun {
                project_index: None,
                repeat_each: None,
                name: Some("app".to_string()),
                r#use: Some(serde_json::json!({ "baseURL": "http://localhost:3000", "colorScheme": "light" })),
                dependencies: vec!["setup".to_string()],
                teardown: None,
                teardown_for: Vec::new(),
                is_teardown: false,
                retries: None,
                timeout: None,
                test_dir: None,
                output_dir: None,
                files: vec!["home.spec.ts".to_string()],
                all_files: vec!["home.spec.ts".to_string()],
                unfiltered: false,
                fully_parallel: true,
                matrix_cell: None,
                engine_override: None,
            },
        ];

        let (expanded, cell_map) = expand_project_runs_for_matrix(runs, &cells);
        // 1 unexpanded setup + 4 expanded app cells = 5 runs.
        assert_eq!(expanded.len(), 5);
        assert_eq!(expanded[0].name.as_deref(), Some("setup"));
        assert!(expanded[0].matrix_cell.is_none());

        assert_eq!(expanded[1].name.as_deref(), Some("app-desktop-light-chromium"));
        assert_eq!(expanded[1].dependencies, vec!["setup".to_string()]);
        assert_eq!(expanded[1].engine_override, Some(EngineKind::Chromium));
        let m1 = expanded[1].matrix_cell.as_ref().expect("matrix_cell");
        assert_eq!(m1.base_project.as_deref(), Some("app"));

        let use_dark_mobile = expanded[4].r#use.as_ref().expect("merged use");
        assert_eq!(use_dark_mobile["baseURL"], "http://localhost:3000");
        assert_eq!(use_dark_mobile["colorScheme"], "dark");
        assert_eq!(use_dark_mobile["viewport"]["width"], 390);
        assert_eq!(use_dark_mobile["viewport"]["height"], 844);
        assert_eq!(use_dark_mobile["isMobile"], true);
        assert_eq!(use_dark_mobile["hasTouch"], true);
        assert_eq!(use_dark_mobile["deviceScaleFactor"], 3);

        // Manifest lookup map contains all 4 synthesized project names (and not setup).
        assert_eq!(cell_map.len(), 4);
        assert!(!cell_map.contains_key("setup"));
        assert_eq!(
            cell_map["app-mobile-dark-chromium"].base_project.as_deref(),
            Some("app")
        );
    }

    #[test]
    fn expand_project_runs_for_matrix_preserves_standalone_teardown_pair() {
        let cells = parse_matrix_spec("desktop,mobile x light x chromium", None, true, true)
            .expect("2-cell matrix")
            .cells;
        let runs = vec![
            ProjectRun {
                project_index: None,
                repeat_each: None,
                name: Some("standalone-setup".to_string()),
                r#use: None,
                dependencies: Vec::new(),
                teardown: Some("cleanup".to_string()),
                teardown_for: Vec::new(),
                is_teardown: false,
                retries: None,
                timeout: None,
                test_dir: None,
                output_dir: None,
                files: vec!["setup.spec.ts".to_string()],
                all_files: vec!["setup.spec.ts".to_string()],
                unfiltered: false,
                fully_parallel: false,
                matrix_cell: None,
                engine_override: None,
            },
            ProjectRun {
                project_index: None,
                repeat_each: None,
                name: Some("cleanup".to_string()),
                r#use: None,
                dependencies: Vec::new(),
                teardown: None,
                teardown_for: vec!["standalone-setup".to_string()],
                is_teardown: true,
                retries: None,
                timeout: None,
                test_dir: None,
                output_dir: None,
                files: vec!["cleanup.spec.ts".to_string()],
                all_files: vec!["cleanup.spec.ts".to_string()],
                unfiltered: true,
                fully_parallel: false,
                matrix_cell: None,
                engine_override: None,
            },
        ];

        let (expanded, cell_map) = expand_project_runs_for_matrix(runs, &cells);
        assert_eq!(expanded.len(), 2);
        assert_eq!(expanded[0].name.as_deref(), Some("standalone-setup"));
        assert!(expanded[0].matrix_cell.is_none());
        assert_eq!(expanded[1].name.as_deref(), Some("cleanup"));
        assert_eq!(expanded[1].teardown_for, vec!["standalone-setup".to_string()]);
        assert!(cell_map.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn ensure_runtime_symlink_handles_concurrent_fresh_runtime_dir() {
        use std::sync::Barrier;

        let root = std::env::temp_dir().join(format!(
            "playright-test-185-concurrent-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let pkg_dir = root.join("pkg");
        std::fs::create_dir_all(pkg_dir.join("dist")).expect("create fake pkg");
        std::fs::write(pkg_dir.join("dist").join("index.mjs"), "export {};\n")
            .expect("write fake index.mjs");
        let pkg_canon = pkg_dir.canonicalize().expect("canonicalize pkg");

        const THREADS: usize = 8;
        const ITERS: usize = 20;

        for iter in 0..ITERS {
            let rt_dir = root.join(format!("rt-{iter}"));
            let barrier = Arc::new(Barrier::new(THREADS));
            let mut handles = Vec::with_capacity(THREADS);
            for _ in 0..THREADS {
                let b = Arc::clone(&barrier);
                let rt = rt_dir.clone();
                let pkg = pkg_dir.clone();
                handles.push(std::thread::spawn(move || {
                    let paths = RuntimePaths::from_root(rt);
                    b.wait();
                    paths.ensure_dirs()?;
                    ensure_runtime_symlink(&paths, &pkg)
                }));
            }
            for h in handles {
                let res = h.join().expect("worker thread panicked");
                assert!(
                    res.is_ok(),
                    "concurrent ensure_runtime_symlink failed on iter {iter}: {res:?}"
                );
            }

            let nm = rt_dir.join("node_modules");
            for rel in [
                "@crewkit/playright",
                "@playright/test",
                "@playwright/test",
                "playwright",
                "playwright-core",
            ] {
                let link = nm.join(rel);
                assert_eq!(
                    link.canonicalize().expect("canonicalize symlink"),
                    pkg_canon,
                    "symlink {rel} did not resolve to pkg_dir"
                );
            }
            assert!(rt_dir.join("bun-preload.mjs").is_file());

            // Ensure no leftover .tmp files in runtime_dir or scope dirs.
            for dir in [
                rt_dir.clone(),
                nm.join("@crewkit"),
                nm.join("@playright"),
                nm.join("@playwright"),
            ] {
                for entry in std::fs::read_dir(&dir).expect("read_dir") {
                    let name = entry.expect("dir entry").file_name();
                    assert!(
                        !name.to_string_lossy().ends_with(".tmp"),
                        "leftover temp file in {}: {:?}",
                        dir.display(),
                        name
                    );
                }
            }
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_symlink_alias_replaces_stale_and_preserves_real_dir() {
        let root = std::env::temp_dir().join(format!(
            "playright-test-185-alias-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let pkg_old = root.join("pkg-old");
        let pkg_new = root.join("pkg-new");
        std::fs::create_dir_all(&pkg_old).expect("create pkg_old");
        std::fs::create_dir_all(&pkg_new).expect("create pkg_new");

        // 1. Dangling symlink is atomically replaced.
        let dangling_link = root.join("nm/@crewkit/playright");
        std::fs::create_dir_all(dangling_link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(root.join("does-not-exist"), &dangling_link).unwrap();
        assert!(ensure_symlink_alias(&dangling_link, &pkg_new).expect("replace dangling"));
        assert_eq!(
            dangling_link.canonicalize().unwrap(),
            pkg_new.canonicalize().unwrap()
        );

        // 2. Stale symlink pointing to old target is atomically replaced.
        let stale_link = root.join("nm/@playright/test");
        std::fs::create_dir_all(stale_link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&pkg_old, &stale_link).unwrap();
        assert!(ensure_symlink_alias(&stale_link, &pkg_new).expect("replace stale"));
        assert_eq!(
            stale_link.canonicalize().unwrap(),
            pkg_new.canonicalize().unwrap()
        );

        // 3. Already-correct symlink returns Ok(false).
        assert!(!ensure_symlink_alias(&stale_link, &pkg_new).expect("idempotent"));

        // 4. Real installed directory is preserved untouched.
        let real_dir = root.join("nm/@playwright/test");
        std::fs::create_dir_all(&real_dir).unwrap();
        assert!(!ensure_symlink_alias(&real_dir, &pkg_new).expect("preserve real dir"));
        assert!(std::fs::read_link(&real_dir).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn loaded_config_meta_accepts_percentage_workers_and_webserver_wait() {
        let meta: LoadedConfigMeta = serde_json::from_value(serde_json::json!({
            "workers": "50%",
            "webServer": {
                "command": "vite preview --port 4173",
                "cwd": "./examples/app",
                "wait": { "stdout": "Local:" },
                "env": { "PORT": "4173" },
                "reuseExistingServer": false
            }
        }))
        .expect("deserialize config with percentage workers and webServer.wait");

        assert!(meta.workers.is_some_and(|w| w >= 1));
        match meta.web_server.expect("web_server") {
            LoadedWebServerField::Single(ws) => {
                assert_eq!(ws.url, None);
                assert_eq!(ws.cwd.as_deref(), Some("./examples/app"));
                assert!(ws.wait.is_some());
                assert_eq!(ws.env.get("PORT").map(String::as_str), Some("4173"));
            }
            _ => panic!("expected Single webServer"),
        }

        let numeric: LoadedConfigMeta = serde_json::from_value(serde_json::json!({ "workers": 3 }))
            .expect("numeric workers");
        assert_eq!(numeric.workers, Some(3));

        assert!(serde_json::from_value::<LoadedConfigMeta>(serde_json::json!({ "workers": "0%" })).is_err());
    }

    #[test]
    fn worker_events_and_recycling_predicate_handle_failures_and_teardown_errors() {
        let done_snake: WorkerEvent =
            serde_json::from_str(r#"{"type":"job_done","ok":true,"had_failure":true}"#).unwrap();
        assert!(matches!(
            done_snake,
            WorkerEvent::JobDone {
                ok: true,
                had_failure: true,
                error: None
            }
        ));
        let done_camel: WorkerEvent =
            serde_json::from_str(r#"{"type":"job_done","ok":true,"hadFailure":true}"#).unwrap();
        assert!(matches!(
            done_camel,
            WorkerEvent::JobDone {
                ok: true,
                had_failure: true,
                ..
            }
        ));
        let td: WorkerEvent = serde_json::from_str(
            r#"{"type":"worker_teardown_error","error":"BOOM_WORKER_TEARDOWN"}"#,
        )
        .unwrap();
        assert!(matches!(
            td,
            WorkerEvent::WorkerTeardownError { ref error } if error == "BOOM_WORKER_TEARDOWN"
        ));
        let wt: WorkerEvent =
            serde_json::from_str(r#"{"type":"worker_teardown","timeoutMs":2500}"#).unwrap();
        assert!(matches!(wt, WorkerEvent::WorkerTeardown { timeout_ms: 2500 }));
        let wi: WorkerEvent =
            serde_json::from_str(r#"{"type":"worker_index","index":7}"#).unwrap();
        assert!(matches!(wi, WorkerEvent::WorkerIndex { index: 7 }));
        let ce: WorkerEvent =
            serde_json::from_str(r#"{"type":"collection_error","message":"bad fixture"}"#)
                .unwrap();
        assert!(matches!(
            ce,
            WorkerEvent::CollectionError { ref message } if message == "bad fixture"
        ));
        let tnr: WorkerEvent =
            serde_json::from_str(r#"{"type":"tests_not_run","count":3}"#).unwrap();
        assert!(matches!(tnr, WorkerEvent::TestsNotRun { count: 3 }));
        let tr: WorkerEvent = serde_json::from_str(
            r#"{"type":"test_result","awaitFailureDecision":true,"file":"a.spec.ts","line":1,"title":"t","titlePath":["t"],"projectName":"","engine":"chromium","status":"failed","durationMs":12}"#,
        )
        .unwrap();
        assert!(matches!(
            tr,
            WorkerEvent::TestResult(ref payload)
                if payload.await_failure_decision && payload.result.title == "t"
        ));

        let base_job = WorkerJobPayload {
            socket_path: "/tmp/test.sock".to_string(),
            web_server_origins: Vec::new(),
            config_path: None,
            spec_files: vec!["a.spec.ts".to_string()],
            grep: None,
            grep_invert: None,
            line_filter: None,
            line_filters: HashMap::new(),
            project_name: None,
            project_index: None,
            project_use: None,
            engine_override: None,
            update_snapshots: false,
            retries: None,
            project_retries: None,
            forbid_only: false,
            results_dir: "test-results".to_string(),
            retention_dir: PathBuf::from("/tmp"),
            global_hooks: None,
            worker_index: 0,
            worker_index_stride: 1,
            max_failures: None,
            parallel_index: 0,
            exclude_tests: Vec::new(),
            include_tests: Vec::new(),
            resume_attempts: Vec::new(),
            collect_only: false,
            list_only: false,
            collect_units: false,
            only_test_ids: Vec::new(),
            repeat_each_index: 0,
            timeout_ms: Some(30_000),
            project_timeout_ms: None,
            metadata: None,
            matrix_cell: None,
        };
        let clean_run = WorkerRun::default();
        assert!(!should_recycle_persistent_worker(
            &base_job, &clean_run, true, false, false
        ));
        assert!(should_recycle_persistent_worker(
            &base_job, &clean_run, true, true, false
        ));
        assert!(should_recycle_persistent_worker(
            &base_job, &clean_run, false, false, false
        ));
        let mut repeat_job = base_job.clone();
        repeat_job.repeat_each_index = 1;
        assert!(should_recycle_persistent_worker(
            &repeat_job, &clean_run, true, false, false
        ));
        let mut retry_job = base_job.clone();
        retry_job.resume_attempts.push(ResumeAttempt {
            file: "a.spec.ts".to_string(),
            line: 1,
            title_path: vec!["t".to_string()],
            attempt: 1,
            error_message: "boom".to_string(),
            duration_ms: 10,
        });
        assert!(should_recycle_persistent_worker(
            &retry_job, &clean_run, true, false, false
        ));
    }

    #[test]
    fn startup_retention_cooldown_respects_max_age_zero_and_dead_pid_scratch() {
        let dir = std::env::temp_dir().join(format!("pr-ret-cd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = RuntimePaths::from_root(dir.clone());
        paths.ensure_dirs().unwrap();

        let mut cfg = PlayRightConfig::default();
        // No stamp yet -> must collect.
        assert!(should_run_startup_retention_collect(&paths, &cfg));

        touch_startup_retention_stamp(&paths);
        // With `max_age_days = 0`, cooldown must NEVER skip collection.
        cfg.retention.insert(
            Kind::Results,
            playright_daemon::retention::Limits {
                max_age_days: Some(0),
                max_mb: None,
            },
        );
        assert!(should_run_startup_retention_collect(&paths, &cfg));

        // Dead-PID `.playright-<pid>-*.tmp` scratch forces collection.
        cfg.retention.clear();
        std::fs::write(paths.runtime_dir.join(".playright-999999-1.tmp"), b"x").unwrap();
        assert!(has_dead_pid_scratch(&paths));
        assert!(should_run_startup_retention_collect(&paths, &cfg));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_prior_file_durations_reads_canonical_history_jsonl() {
        let dir = std::env::temp_dir().join(format!("pr-lpt-hist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let hist = dir.join(".playright").join("history.jsonl");
        std::fs::create_dir_all(hist.parent().unwrap()).unwrap();
        std::fs::write(
            &hist,
            "{\"runId\":\"r1\",\"timestampSecs\":1,\"tests\":[{\"testId\":\"t1\",\"file\":\"tests/slow.spec.ts\",\"title\":\"slow\",\"engine\":\"chromium\",\"status\":\"passed\",\"retries\":0,\"durationMs\":4200}]}\n",
        )
        .unwrap();
        let durations = load_prior_file_durations(&dir);
        assert_eq!(durations.get("tests/slow.spec.ts"), Some(&4200));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_prematched_files_filters_subset_and_falls_back_on_unknown_file() {
        let mut matched = HashMap::new();
        matched.insert(
            "app".to_string(),
            vec!["/a/b.spec.ts".to_string(), "/a/a.spec.ts".to_string()],
        );
        let pre = PreMatchedProjectFiles {
            candidates: ["/a/a.spec.ts", "/a/b.spec.ts", "/a/c.spec.ts"]
                .into_iter()
                .map(String::from)
                .collect(),
            matched,
            error: None,
        };
        let cfg = Path::new("/a/playright.config.ts");

        // Subset preserves requested spec order.
        let subset = vec![PathBuf::from("/a/a.spec.ts"), PathBuf::from("/a/c.spec.ts")];
        let got = resolve_prematched_files(&pre, &subset, cfg).unwrap().unwrap();
        assert_eq!(got.get("app").unwrap(), &vec!["/a/a.spec.ts".to_string()]);

        // Unknown file triggers fallback (`Ok(None)`).
        let with_new = vec![PathBuf::from("/a/a.spec.ts"), PathBuf::from("/a/new.spec.ts")];
        assert!(resolve_prematched_files(&pre, &with_new, cfg).unwrap().is_none());

        // Matcher error propagates cleanly.
        let pre_err = PreMatchedProjectFiles {
            candidates: HashSet::new(),
            matched: HashMap::new(),
            error: Some("unbalanced '{'".to_string()),
        };
        assert!(resolve_prematched_files(&pre_err, &subset, cfg).is_err());
    }

    #[tokio::test]
    async fn load_config_and_match_metadata_survives_symlink_cycle_and_skips_walk_for_explicit_targets()
    {
        let Ok((runtime_bin, is_bun)) = detect_js_runtime() else {
            return;
        };
        let ws = std::env::temp_dir().join(format!(
            "pr-cfg-loop-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&ws);
        let tests_dir = ws.join("tests");
        let pkg_dir = ws.join("pkg");
        let nm_root = ws.join("nm");
        let rt_dir = ws.join("rt");
        std::fs::create_dir_all(&tests_dir).unwrap();
        std::fs::create_dir_all(pkg_dir.join("dist")).unwrap();
        std::fs::create_dir_all(&nm_root).unwrap();
        std::fs::write(pkg_dir.join("dist/index.js"), "export {};\n").unwrap();
        let spec_a = tests_dir.join("a.spec.ts");
        let spec_b = tests_dir.join("b.spec.ts");
        std::fs::write(&spec_a, "// a\n").unwrap();
        std::fs::write(&spec_b, "// b\n").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&tests_dir, tests_dir.join("loop")).unwrap();
        }
        let cfg_path = ws.join("playright.config.mjs");
        std::fs::write(
            &cfg_path,
            "export default { testDir: './tests', testMatch: '**/*.spec.ts' };\n",
        )
        .unwrap();

        let paths = RuntimePaths::from_root(rt_dir);
        paths.ensure_dirs().unwrap();

        // Full walk must terminate cleanly even with a `tests/loop -> tests` symlink cycle.
        let (meta, pre_opt) = load_config_and_match_metadata(
            &paths,
            &runtime_bin,
            is_bun,
            &cfg_path,
            &nm_root,
            &pkg_dir,
            &ws,
            None,
        )
        .await
        .unwrap();
        assert!(meta.has_matchers);
        let pre = pre_opt.expect("prematched project files");
        assert!(pre.error.is_none());
        let canon_a = spec_a.canonicalize().unwrap();
        let canon_b = spec_b.canonicalize().unwrap();
        let canon_a_str = canon_a.to_string_lossy().to_string();
        let canon_b_str = canon_b.to_string_lossy().to_string();
        assert!(pre.candidates.contains(&canon_a_str));
        assert!(pre.candidates.contains(&canon_b_str));

        // Explicit target list must skip walking `baseDir` and evaluate only the targeted file.
        let (_, pre_explicit_opt) = load_config_and_match_metadata(
            &paths,
            &runtime_bin,
            is_bun,
            &cfg_path,
            &nm_root,
            &pkg_dir,
            &ws,
            Some(std::slice::from_ref(&canon_a)),
        )
        .await
        .unwrap();
        let pre_explicit = pre_explicit_opt.expect("prematched explicit target");
        assert_eq!(pre_explicit.candidates.len(), 1);
        assert!(pre_explicit.candidates.contains(&canon_a_str));
        assert!(!pre_explicit.candidates.contains(&canon_b_str));

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn t2_1_module_hooks_and_bun_preload_intercept_bare_playwright_and_reporter() {
        let root = std::env::temp_dir().join(format!(
            "playright-t21-hooks-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let pkg_dir = root.join("fake-sdk");
        std::fs::create_dir_all(pkg_dir.join("dist")).unwrap();
        std::fs::write(
            pkg_dir.join("package.json"),
            r#"{"name":"@crewkit/playright","type":"module","exports":{".":"./dist/index.js","./test":"./dist/index.js","./reporter":"./dist/reporter.js"}}"#,
        )
        .unwrap();
        std::fs::write(
            pkg_dir.join("dist").join("index.js"),
            "export const PLAYRIGHT_SENTINEL = 'sdk-index-ok';\nexport default { PLAYRIGHT_SENTINEL };\n",
        )
        .unwrap();
        std::fs::write(
            pkg_dir.join("dist").join("reporter.js"),
            "export const REPORTER_SENTINEL = 'sdk-reporter-ok';\nexport default { REPORTER_SENTINEL };\n",
        )
        .unwrap();

        let paths = RuntimePaths::from_root(root.join("rt"));
        paths.ensure_dirs().unwrap();
        let nm_root = ensure_runtime_symlink(&paths, &pkg_dir).unwrap();

        // Verify all 5 symlinks exist and point to pkg_dir.
        let pkg_canon = pkg_dir.canonicalize().unwrap();
        for rel in [
            "@crewkit/playright",
            "@playright/test",
            "@playwright/test",
            "playwright",
            "playwright-core",
        ] {
            assert_eq!(
                nm_root.join(rel).canonicalize().unwrap(),
                pkg_canon,
                "symlink {rel} must point to fake-sdk"
            );
        }

        // Verify bun-preload.mjs contains all required specifiers.
        let preload = std::fs::read_to_string(paths.runtime_dir.join("bun-preload.mjs")).unwrap();
        for spec in [
            "'playwright'",
            "'playwright/test'",
            "'playwright-core'",
            "'@playwright/test/reporter'",
        ] {
            assert!(
                preload.contains(spec),
                "bun-preload.mjs missing specifier {spec}:\n{preload}"
            );
        }

        // Verify NODE_REGISTER_HOOKS contains all required specifiers.
        for spec in [
            "'playwright'",
            "'playwright/test'",
            "'playwright-core'",
            "'@playwright/test/reporter'",
        ] {
            assert!(
                NODE_REGISTER_HOOKS.contains(spec),
                "NODE_REGISTER_HOOKS missing specifier {spec}"
            );
        }

        // Live ESM + CJS interception check under isolated temp dir (zero playwright installed).
        let esm_probe = root.join("probe.mjs");
        std::fs::write(
            &esm_probe,
            "import * as pw from 'playwright';\n\
             import * as pwt from 'playwright/test';\n\
             import * as pwc from 'playwright-core';\n\
             import * as rep from '@playwright/test/reporter';\n\
             console.log(JSON.stringify({ esm: [pw.PLAYRIGHT_SENTINEL, pwt.PLAYRIGHT_SENTINEL, pwc.PLAYRIGHT_SENTINEL, rep.REPORTER_SENTINEL] }));\n",
        )
        .unwrap();
        let cjs_probe = root.join("probe.cjs");
        std::fs::write(
            &cjs_probe,
            "const pw = require('playwright');\n\
             const pwt = require('playwright/test');\n\
             const pwc = require('playwright-core');\n\
             const rep = require('@playwright/test/reporter');\n\
             console.log(JSON.stringify({ cjs: [pw.PLAYRIGHT_SENTINEL, pwt.PLAYRIGHT_SENTINEL, pwc.PLAYRIGHT_SENTINEL, rep.REPORTER_SENTINEL] }));\n",
        )
        .unwrap();

        let expected = serde_json::json!([
            "sdk-index-ok",
            "sdk-index-ok",
            "sdk-index-ok",
            "sdk-reporter-ok"
        ]);

        // Test Node if available and >= 22.18.0
        let path_var = std::env::var_os("PATH").unwrap_or_default();
        if let Some(node_bin) = std::env::split_paths(&path_var).find_map(|d| {
            let p = d.join("node");
            if p.is_file() {
                let s = p.to_string_lossy().to_string();
                node_meets_min_version(&s).ok().map(|()| s)
            } else {
                None
            }
        }) {
            let import_arg = build_node_register_hooks_import_arg(
                &resolve_index_entrypoint(&pkg_dir, false),
                &resolve_reporter_entrypoint(&pkg_dir, false),
                None,
            );
            for (key, probe) in [("esm", &esm_probe), ("cjs", &cjs_probe)] {
                let out = std::process::Command::new(&node_bin)
                    .current_dir(&root)
                    .env("NODE_PATH", build_node_path_env(&nm_root))
                    .arg(&import_arg)
                    .arg(probe)
                    .output()
                    .expect("run node probe");
                assert!(
                    out.status.success(),
                    "node {key} probe failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let val: serde_json::Value =
                    serde_json::from_slice(&out.stdout).expect("parse node probe JSON");
                assert_eq!(val[key], expected, "node {key} interception mismatch");
            }
        }

        // Test Bun if available
        if let Some(bun_bin) = std::env::split_paths(&path_var).find_map(|d| {
            let p = d.join("bun");
            p.is_file().then(|| p.to_string_lossy().to_string())
        }) {
            let preload_path = bun_preload_path(&nm_root).expect("bun-preload.mjs");
            for (key, probe) in [("esm", &esm_probe), ("cjs", &cjs_probe)] {
                let out = std::process::Command::new(&bun_bin)
                    .current_dir(&root)
                    .env("NODE_PATH", build_node_path_env(&nm_root))
                    .args(["--no-install", "--preload"])
                    .arg(&preload_path)
                    .arg(probe)
                    .output()
                    .expect("run bun probe");
                assert!(
                    out.status.success(),
                    "bun {key} probe failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let val: serde_json::Value =
                    serde_json::from_slice(&out.stdout).expect("parse bun probe JSON");
                assert_eq!(val[key], expected, "bun {key} interception mismatch");
            }
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn t2_1_use_default_browser_type_maps_chromium_webkit_and_rejects_firefox() {
        let mut wk_use = serde_json::json!({ "defaultBrowserType": "webkit" });
        let resolved =
            resolve_use_engine_config(None, Some(&mut wk_use), None, true).expect("webkit ok");
        assert_eq!(resolved, Some(EngineKind::WebKit));
        assert_eq!(wk_use["engine"], "webkit");

        let mut ch_use = serde_json::json!({ "defaultBrowserType": "chromium" });
        let resolved =
            resolve_use_engine_config(None, Some(&mut ch_use), None, true).expect("chromium ok");
        assert_eq!(resolved, Some(EngineKind::Chromium));
        assert_eq!(ch_use["engine"], "chromium");

        // Explicit `engine` takes precedence over `defaultBrowserType`.
        let mut override_use =
            serde_json::json!({ "engine": "chromium", "defaultBrowserType": "firefox" });
        let resolved = resolve_use_engine_config(None, Some(&mut override_use), None, true)
            .expect("explicit engine wins");
        assert_eq!(resolved, Some(EngineKind::Chromium));

        // Explicit `browserName` takes precedence over `defaultBrowserType`.
        let mut bname_use =
            serde_json::json!({ "browserName": "webkit", "defaultBrowserType": "chromium" });
        let resolved = resolve_use_engine_config(None, Some(&mut bname_use), None, true)
            .expect("browserName wins");
        assert_eq!(resolved, Some(EngineKind::WebKit));
        assert_eq!(bname_use["engine"], "webkit");

        // `defaultBrowserType: 'firefox'` rejects cleanly with UnsupportedByEngine.
        let mut ff_use = serde_json::json!({ "defaultBrowserType": "firefox" });
        let err = resolve_use_engine_config(None, Some(&mut ff_use), None, true)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("UnsupportedByEngine") && err.contains("firefox"),
            "unexpected error: {err}"
        );

        // CLI `--browser chromium` overrides config `defaultBrowserType: 'firefox'`.
        let resolved_cli = resolve_use_engine_config(
            None,
            Some(&mut ff_use),
            Some(EngineKind::Chromium),
            true,
        )
        .expect("CLI override wins");
        assert_eq!(resolved_cli, Some(EngineKind::Chromium));

        // Top-level config `use.defaultBrowserType: 'firefox'` rejects when no project overrides it.
        let top_ff = serde_json::json!({ "defaultBrowserType": "firefox\x1b[31m\n" });
        let err_top = resolve_use_engine_config(Some(&top_ff), None, None, true)
            .unwrap_err()
            .to_string();
        assert!(err_top.contains("UnsupportedByEngine"));
        assert!(!err_top.contains('\x1b'), "must sanitize control chars: {err_top:?}");
        assert!(!err_top.contains("[31m"), "must strip CSI escape sequence params: {err_top:?}");
    }

    #[test]
    fn t2_2_projects_teardown_ordering_project_filter_and_cycle_validation() {
        let with_teardown = |name: &str, deps: &[&str], td: Option<&str>| {
            let mut p = project(name, deps);
            p.teardown = td.map(ToString::to_string);
            p
        };

        // Even when `cleanup` is listed FIRST in config, it runs LAST (after setup & all dependents).
        let cfg = [
            with_teardown("cleanup", &[], None),
            with_teardown("app-b", &["setup"], None),
            with_teardown("setup", &[], Some("cleanup")),
            with_teardown("app-a", &["setup"], None),
            with_teardown("unrelated", &[], None),
        ];
        let ordered = order_projects(&cfg, None).unwrap();
        let pos = |n: &str| names(&ordered).iter().position(|x| *x == n).unwrap();
        assert!(pos("setup") < pos("app-a"));
        assert!(pos("setup") < pos("app-b"));
        assert!(pos("app-a") < pos("cleanup"));
        assert!(pos("app-b") < pos("cleanup"));

        // `--project=app-a` dependency closure pulls in BOTH `setup` AND `cleanup`, excluding `app-b`/`unrelated`.
        let only_app = order_projects(&cfg, Some("app-a")).unwrap();
        assert_eq!(names(&only_app), ["setup", "app-a", "cleanup"]);

        // Explicit `--project=cleanup` runs `cleanup` standalone.
        let only_cleanup = order_projects(&cfg, Some("cleanup")).unwrap();
        assert_eq!(names(&only_cleanup), ["cleanup"]);

        // Nested setups unwind LIFO: setup1 -> setup2 -> app -> td2 -> td1.
        let nested = [
            with_teardown("td1", &[], None),
            with_teardown("td2", &[], None),
            with_teardown("app", &["setup2"], None),
            with_teardown("setup2", &["setup1"], Some("td2")),
            with_teardown("setup1", &[], Some("td1")),
        ];
        assert_eq!(
            names(&order_projects(&nested, Some("app")).unwrap()),
            ["setup1", "setup2", "app", "td2", "td1"]
        );

        // Unknown teardown target fails fast.
        let unknown = [with_teardown("setup", &[], Some("missing-td"))];
        let err = order_projects(&unknown, None).unwrap_err().to_string();
        assert!(err.contains("missing-td") && err.contains("teardown"), "{err}");

        // Self-teardown fails fast.
        let self_td = [with_teardown("setup", &[], Some("setup"))];
        let err = order_projects(&self_td, None).unwrap_err().to_string();
        assert!(err.contains("cycle") && err.contains("setup"), "{err}");

        // Mutual teardown cycle fails fast.
        let mutual = [
            with_teardown("a", &[], Some("b")),
            with_teardown("b", &[], Some("a")),
        ];
        let err = order_projects(&mutual, None).unwrap_err().to_string();
        assert!(err.contains("cycle"), "{err}");

        // Dependency + teardown cycle (`app` depends on both `setup` and `cleanup`) fails fast.
        let dep_td_cycle = [
            with_teardown("setup", &[], Some("cleanup")),
            with_teardown("cleanup", &[], None),
            with_teardown("app", &["setup", "cleanup"], None),
        ];
        let err = order_projects(&dep_td_cycle, None).unwrap_err().to_string();
        assert!(err.contains("cycle"), "{err}");
    }

    #[test]
    fn t2_2_projects_teardown_scheduler_handles_setup_failure_and_max_failures() {
        let mk_run = |name: &str,
                      deps: &[&str],
                      td: Option<&str>,
                      is_td: bool,
                      td_for: &[&str],
                      files: &[&str]| ProjectRun {
            project_index: None,
            repeat_each: None,
            name: Some(name.to_string()),
            r#use: None,
            dependencies: deps.iter().map(|s| s.to_string()).collect(),
            teardown: td.map(ToString::to_string),
            teardown_for: td_for.iter().map(|s| s.to_string()).collect(),
            is_teardown: is_td,
            retries: None,
            timeout: None,
            test_dir: None,
            output_dir: None,
            files: files.iter().map(|s| s.to_string()).collect(),
            all_files: files.iter().map(|s| s.to_string()).collect(),
            unfiltered: false,
            fully_parallel: false,
            matrix_cell: None,
            engine_override: None,
        };

        let setup = mk_run("setup", &[], Some("cleanup"), false, &[], &["s.ts"]);
        let app = mk_run("app", &["setup"], None, false, &[], &["a.spec.ts"]);
        let app2 = mk_run("app2", &["setup"], None, false, &[], &["b.spec.ts"]);
        let cleanup = mk_run("cleanup", &[], None, true, &["setup"], &["c.ts"]);

        // 1. Teardown NEVER runs standalone if setup never started.
        let empty_set = HashSet::new();
        assert_eq!(
            decide_project_action(&cleanup, None, &empty_set, &empty_set),
            ProjectAction::SkipTeardownNotTriggered
        );

        // 2. Setup failed -> app skipped, cleanup STILL runs!
        let started = HashSet::from(["setup".to_string()]);
        let failed = HashSet::from(["setup".to_string()]);
        assert_eq!(
            decide_project_action(&app, None, &started, &failed),
            ProjectAction::SkipDependencyFailed {
                dep: "setup".to_string()
            }
        );
        assert_eq!(
            decide_project_action(&cleanup, None, &started, &failed),
            ProjectAction::Run {
                ignore_max_failures: true
            }
        );

        // 3. `--max-failures=1` tripped during `app` -> `app2` skipped, `cleanup` STILL runs!
        let stop = RunStopState::new(Some(1), None, None);
        stop.record_failure();
        assert_eq!(stop.reason(), Some(StopReason::MaxFailures(1)));
        assert_eq!(
            decide_project_action(&app2, stop.reason(), &started, &empty_set),
            ProjectAction::SkipStopped {
                is_global_timeout: false
            }
        );
        assert_eq!(
            decide_project_action(&cleanup, stop.reason(), &started, &empty_set),
            ProjectAction::Run {
                ignore_max_failures: true
            }
        );
        // `for_teardown()` clears MaxFailures stop state so cleanup workers execute cleanly.
        let td_stop = stop.for_teardown();
        assert!(!td_stop.is_stopped());

        // 4. `--max-failures=1` tripped BEFORE `setup` started -> `setup` skipped AND `cleanup` skipped.
        assert_eq!(
            decide_project_action(&setup, stop.reason(), &empty_set, &empty_set),
            ProjectAction::SkipStopped {
                is_global_timeout: false
            }
        );
        assert_eq!(
            decide_project_action(&cleanup, stop.reason(), &empty_set, &empty_set),
            ProjectAction::SkipTeardownNotTriggered
        );
    }

    #[test]
    fn t2_2_projects_teardown_coupled_across_shards() {
        let mk_run = |name: &str,
                      deps: &[&str],
                      td: Option<&str>,
                      is_td: bool,
                      td_for: &[&str],
                      files: &[&str]| ProjectRun {
            project_index: None,
            repeat_each: None,
            name: Some(name.to_string()),
            r#use: None,
            dependencies: deps.iter().map(|s| s.to_string()).collect(),
            teardown: td.map(ToString::to_string),
            teardown_for: td_for.iter().map(|s| s.to_string()).collect(),
            is_teardown: is_td,
            retries: None,
            timeout: None,
            test_dir: None,
            output_dir: None,
            files: files.iter().map(|s| s.to_string()).collect(),
            all_files: files.iter().map(|s| s.to_string()).collect(),
            unfiltered: false,
            fully_parallel: false,
            matrix_cell: None,
            engine_override: None,
        };

        // Shard 1/2 gets `a.spec.ts` -> both `setup` and `cleanup` are restored whole.
        let mut s1 = vec![
            mk_run("setup", &[], Some("cleanup"), false, &[], &["setup.ts"]),
            mk_run("app", &["setup"], None, false, &[], &["b.spec.ts", "a.spec.ts"]),
            mk_run("cleanup", &[], None, true, &["setup"], &["teardown.ts"]),
        ];
        apply_shard(&mut s1, ShardSpec { current: 1, total: 2 });
        assert!(s1[0].files.is_empty(), "setup excluded from direct sharding");
        assert_eq!(s1[1].files, ["a.spec.ts"]);
        assert!(s1[2].files.is_empty(), "cleanup excluded from direct sharding");

        let needed_deps = dependencies_to_run_whole(s1.iter().filter_map(|p| {
            if p.is_teardown {
                return None;
            }
            Some((p.name.as_deref()?, p.dependencies.as_slice(), !p.files.is_empty()))
        }));
        assert!(needed_deps.contains("setup"));
        let needed_tds = teardowns_to_run_whole(&s1, &needed_deps);
        assert!(needed_tds.contains("cleanup"));

        // Shard 3/3 gets 0 app files -> neither `setup` nor `cleanup` is needed.
        let mut s3 = vec![
            mk_run("setup", &[], Some("cleanup"), false, &[], &["setup.ts"]),
            mk_run("app", &["setup"], None, false, &[], &["b.spec.ts", "a.spec.ts"]),
            mk_run("cleanup", &[], None, true, &["setup"], &["teardown.ts"]),
        ];
        apply_shard(&mut s3, ShardSpec { current: 3, total: 3 });
        assert!(s3.iter().all(|p| p.files.is_empty()));
        let needed_deps3 = dependencies_to_run_whole(s3.iter().filter_map(|p| {
            if p.is_teardown {
                return None;
            }
            Some((p.name.as_deref()?, p.dependencies.as_slice(), !p.files.is_empty()))
        }));
        assert!(needed_deps3.is_empty());
        assert!(teardowns_to_run_whole(&s3, &needed_deps3).is_empty());
    }

    #[test]
    fn t2_2_per_project_overrides_and_path_traversal_guards() {
        let meta: LoadedConfigMeta = serde_json::from_str(
            r#"{
                "retries": 1,
                "projects": [
                    {
                        "name": "mobile",
                        "testDir": "./e2e/mobile",
                        "outputDir": "./artifacts/mobile",
                        "retries": 3,
                        "timeout": 45000,
                        "teardown": "cleanup"
                    }
                ]
            }"#,
        )
        .expect("parse project overrides");
        let p = &meta.projects.as_ref().unwrap()[0];
        assert_eq!(p.test_dir.as_deref(), Some("./e2e/mobile"));
        assert_eq!(p.output_dir.as_deref(), Some("./artifacts/mobile"));
        assert_eq!(p.retries, Some(3));
        assert_eq!(p.timeout, Some(45_000));
        assert_eq!(p.teardown.as_deref(), Some("cleanup"));

        // Path resolution & security traversal rejection
        let root = std::env::temp_dir().join(format!(
            "playright-t22-dirs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let cfg_dir = root.join("project");
        let outside_dir = root.join("outside");
        std::fs::create_dir_all(cfg_dir.join("e2e/mobile")).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        let ok_td = resolve_project_dir(&cfg_dir, "./e2e/mobile", "testDir", "mobile").unwrap();
        assert_eq!(ok_td, cfg_dir.canonicalize().unwrap().join("e2e/mobile"));

        let ok_out =
            resolve_project_dir(&cfg_dir, "./artifacts/mobile", "outputDir", "mobile").unwrap();
        assert_eq!(
            ok_out,
            cfg_dir.canonicalize().unwrap().join("artifacts/mobile")
        );

        // NUL byte rejected
        assert!(resolve_project_dir(&cfg_dir, "./e2e\0bad", "testDir", "mobile").is_err());
        // Relative `..` escape outside config_dir rejected
        assert!(resolve_project_dir(&cfg_dir, "../outside", "testDir", "mobile").is_err());
        assert!(resolve_project_dir(&cfg_dir, "../../etc", "outputDir", "mobile").is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&outside_dir, cfg_dir.join("escape-link")).unwrap();
            assert!(
                resolve_project_dir(&cfg_dir, "./escape-link", "testDir", "mobile").is_err(),
                "relative symlink escaping config_dir must be rejected"
            );
            assert!(
                resolve_project_dir(&cfg_dir, "./escape-link/nested", "outputDir", "mobile")
                    .is_err(),
                "symlink ancestor escaping config_dir must be rejected"
            );
            let abs_link = root.join("abs-escape-link");
            symlink(&outside_dir, &abs_link).unwrap();
            assert!(
                resolve_project_dir(
                    &cfg_dir,
                    &abs_link.join("nested").to_string_lossy(),
                    "outputDir",
                    "mobile"
                )
                .is_err(),
                "absolute ancestor symlink must be rejected"
            );
        }

        // Verify `apply_project_job_overrides` precedence against CLI `--retries` / `--timeout` / `--output`.
        let run = ProjectRun {
            project_index: Some(0),
            repeat_each: None,
            name: Some("mobile".to_string()),
            r#use: None,
            dependencies: Vec::new(),
            teardown: None,
            teardown_for: Vec::new(),
            is_teardown: false,
            retries: Some(3),
            timeout: Some(45_000),
            test_dir: Some(ok_td),
            output_dir: Some(ok_out.clone()),
            files: vec!["a.spec.ts".to_string()],
            all_files: vec!["a.spec.ts".to_string()],
            unfiltered: false,
            fully_parallel: false,
            matrix_cell: None,
            engine_override: None,
        };
        let template = WorkerJobPayload {
            socket_path: "/tmp/s.sock".to_string(),
            web_server_origins: Vec::new(),
            config_path: None,
            spec_files: Vec::new(),
            grep: None,
            grep_invert: None,
            line_filter: None,
            line_filters: HashMap::new(),
            project_name: None,
            project_index: None,
            project_use: None,
            engine_override: None,
            update_snapshots: false,
            retries: None,
            project_retries: None,
            forbid_only: false,
            results_dir: "/top/test-results".to_string(),
            retention_dir: PathBuf::from("/tmp"),
            global_hooks: None,
            worker_index: 0,
            worker_index_stride: 1,
            max_failures: None,
            parallel_index: 0,
            exclude_tests: Vec::new(),
            include_tests: Vec::new(),
            resume_attempts: Vec::new(),
            collect_only: false,
            list_only: false,
            collect_units: false,
            only_test_ids: Vec::new(),
            repeat_each_index: 0,
            timeout_ms: None,
            project_timeout_ms: None,
            metadata: None,
            matrix_cell: None,
        };

        // Without CLI flags: per-project retries/timeout/outputDir apply.
        let mut job_proj = template.clone();
        apply_project_job_overrides(&mut job_proj, &run, false);
        assert_eq!(job_proj.retries, None);
        assert_eq!(job_proj.project_retries, Some(3));
        assert_eq!(job_proj.timeout_ms, None);
        assert_eq!(job_proj.project_timeout_ms, Some(45_000));
        assert_eq!(job_proj.results_dir, ok_out.to_string_lossy());

        // With CLI flags: CLI retries/timeout/outputDir win.
        let mut job_cli = WorkerJobPayload {
            retries: Some(1),
            timeout_ms: Some(10_000),
            ..template
        };
        apply_project_job_overrides(&mut job_cli, &run, true);
        assert_eq!(job_cli.retries, Some(1));
        assert_eq!(job_cli.project_retries, None);
        assert_eq!(job_cli.timeout_ms, Some(10_000));
        assert_eq!(job_cli.project_timeout_ms, None);
        assert_eq!(job_cli.results_dir, "/top/test-results");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn t2_2_global_setup_and_teardown_accept_single_string_or_array() {
        let cfg_dir = Path::new("/workspace/e2e");

        // Single strings
        let single: LoadedConfigMeta = serde_json::from_str(
            r#"{ "globalSetup": "./setup.ts", "globalTeardown": "/abs/teardown.ts" }"#,
        )
        .expect("parse single global hooks");
        let setup_list = single.global_setup.unwrap().into_resolved(cfg_dir).unwrap();
        let td_list = single.global_teardown.unwrap().into_resolved(cfg_dir).unwrap();
        assert_eq!(setup_list, ["/workspace/e2e/./setup.ts"]);
        assert_eq!(td_list, ["/abs/teardown.ts"]);
        let wire_single = GlobalHooksPayload {
            setup: GlobalHookWire::from_resolved(setup_list),
            teardown: GlobalHookWire::from_resolved(td_list),
        };
        let wire_json = serde_json::to_value(&wire_single).unwrap();
        assert_eq!(wire_json["setup"], "/workspace/e2e/./setup.ts");
        assert_eq!(wire_json["teardown"], "/abs/teardown.ts");

        // Arrays preserve exact order
        let arr: LoadedConfigMeta = serde_json::from_str(
            r#"{
                "globalSetup": ["./first.ts", "./second.ts"],
                "globalTeardown": ["./td-1.ts", "./td-2.ts"]
            }"#,
        )
        .expect("parse array global hooks");
        let setup_arr = arr.global_setup.unwrap().into_resolved(cfg_dir).unwrap();
        let td_arr = arr.global_teardown.unwrap().into_resolved(cfg_dir).unwrap();
        assert_eq!(setup_arr, ["/workspace/e2e/./first.ts", "/workspace/e2e/./second.ts"]);
        assert_eq!(td_arr, ["/workspace/e2e/./td-1.ts", "/workspace/e2e/./td-2.ts"]);
        let wire_arr = GlobalHooksPayload {
            setup: GlobalHookWire::from_resolved(setup_arr),
            teardown: GlobalHookWire::from_resolved(td_arr),
        };
        let arr_json = serde_json::to_value(&wire_arr).unwrap();
        assert_eq!(
            arr_json["setup"],
            serde_json::json!(["/workspace/e2e/./first.ts", "/workspace/e2e/./second.ts"])
        );
        assert_eq!(
            arr_json["teardown"],
            serde_json::json!(["/workspace/e2e/./td-1.ts", "/workspace/e2e/./td-2.ts"])
        );

        // Empty array yields None (no hook process spawned)
        let empty: LoadedConfigMeta =
            serde_json::from_str(r#"{ "globalSetup": [], "globalTeardown": [] }"#)
                .expect("parse empty array global hooks");
        assert_eq!(
            GlobalHookWire::from_resolved(empty.global_setup.unwrap().into_resolved(cfg_dir).unwrap()),
            None
        );

        // NUL byte rejected
        let nul = LoadedGlobalHook::Multiple(vec!["./ok.ts".to_string(), "./bad\0.ts".to_string()]);
        assert!(nul.into_resolved(cfg_dir).is_err());
    }

    #[tokio::test]
    async fn t2_2_load_config_prematch_blocks_project_test_dir_escape_and_symlinks() {
        let Ok((runtime_bin, is_bun)) = detect_js_runtime() else {
            return;
        };
        let root = std::env::temp_dir().join(format!(
            "playright-t22-prematch-escape-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let ws = root.join("workspace");
        let outside = root.join("outside");
        let rt_dir = root.join("rt");
        let pkg_dir = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test"));
        std::fs::create_dir_all(ws.join("tests")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&rt_dir).unwrap();
        let ok_spec = ws.join("tests/ok.spec.ts");
        let secret_spec = outside.join("secret.spec.ts");
        std::fs::write(&ok_spec, "export const ok = 1;\n").unwrap();
        std::fs::write(&secret_spec, "export const secret = 1;\n").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, ws.join("escape-link")).unwrap();
        }
        let cfg_path = ws.join("playright.config.mjs");
        std::fs::write(
            &cfg_path,
            "export default {\n\
               testDir: './tests',\n\
               testMatch: '**/*.spec.ts',\n\
               projects: [\n\
                 { name: 'ok', testDir: './tests' },\n\
                 { name: 'rel-escape', testDir: '../outside' },\n\
                 { name: 'sym-escape', testDir: './escape-link' },\n\
               ],\n\
             };\n",
        )
        .unwrap();

        let paths = RuntimePaths::from_root(rt_dir);
        paths.ensure_dirs().unwrap();
        let nm_root = ensure_runtime_symlink(&paths, &pkg_dir).unwrap();

        let (_meta, pre_opt) = load_config_and_match_metadata(
            &paths,
            &runtime_bin,
            is_bun,
            &cfg_path,
            &nm_root,
            &pkg_dir,
            &ws,
            None,
        )
        .await
        .unwrap();
        let pre = pre_opt.expect("prematched");
        let ok_canon = ok_spec.canonicalize().unwrap().to_string_lossy().to_string();
        let secret_canon = secret_spec
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(pre.candidates.contains(&ok_canon));
        assert!(
            !pre.candidates.contains(&secret_canon),
            "pre-walk must NEVER traverse escaped project.testDir: {:?}",
            pre.candidates
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_loop_watchdog_grace_ms_parses_and_clamps() {
        assert_eq!(parse_watchdog_ms(None, SYNC_LOOP_WATCHDOG_GRACE_MS), 1_500);
        assert_eq!(
            parse_watchdog_ms(Some("300"), SYNC_LOOP_WATCHDOG_GRACE_MS),
            300
        );
        assert_eq!(
            parse_watchdog_ms(Some("  450  "), SYNC_LOOP_WATCHDOG_GRACE_MS),
            450
        );
        assert_eq!(
            parse_watchdog_ms(Some("50"), SYNC_LOOP_WATCHDOG_GRACE_MS),
            200
        );
        assert_eq!(
            parse_watchdog_ms(Some("120000"), SYNC_LOOP_WATCHDOG_GRACE_MS),
            60_000
        );
        assert_eq!(
            parse_watchdog_ms(Some("not-a-number"), SYNC_LOOP_WATCHDOG_GRACE_MS),
            1_500
        );
        // Without PLAYRIGHT_SYNC_LOOP_WATCHDOG_GRACE_MS set in env, default stays 1_500.
        if std::env::var_os("PLAYRIGHT_SYNC_LOOP_WATCHDOG_GRACE_MS").is_none() {
            assert_eq!(sync_loop_watchdog_grace_ms(), 1_500);
        }
    }
}
