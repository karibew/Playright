use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const SKIPPED_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    "dist",
    "build",
    "test-results",
    "playwright-report",
    ".auth",
    "target",
];

const CONFIG_FILENAMES: &[&str] = &[
    "playwright.config.ts",
    "playwright.config.mts",
    "playwright.config.cts",
    "playwright.config.js",
    "playwright.config.mjs",
    "playwright.config.cjs",
    "playright.config.ts",
    "playright.config.mts",
    "playright.config.cts",
    "playright.config.js",
    "playright.config.mjs",
    "playright.config.cjs",
];

const JS_TS_EXTENSIONS: &[&str] = &["ts", "tsx", "js", "jsx", "mts", "mjs", "cts", "cjs"];

const DEFAULT_TEST_DIR_NAMES: &[&str] = &[
    "tests",
    "test",
    "e2e",
    "__tests__",
    "playwright",
    "specs",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupportStatus {
    Unsupported,
    Partial,
    Supported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingCategory {
    Import,
    Engine,
    Api,
    Assertion,
    Config,
    Reporter,
    Fixture,
    Platform,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadinessVerdict {
    DropInReady,
    ReadyWithMinorCaveats,
    NeedsAdjustments,
}

impl ReadinessVerdict {
    pub fn label(self) -> &'static str {
        match self {
            ReadinessVerdict::DropInReady => "Drop-in Ready",
            ReadinessVerdict::ReadyWithMinorCaveats => "Ready with Minor Caveats",
            ReadinessVerdict::NeedsAdjustments => "Needs Adjustments",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Location {
    pub file: String,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Finding {
    pub id: String,
    pub feature: String,
    pub category: FindingCategory,
    pub status: SupportStatus,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    pub count: usize,
    pub locations: Vec<Location>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportSummary {
    pub config_files: usize,
    pub spec_files: usize,
    pub helper_files: usize,
    pub workflow_files: usize,
    pub total_files_scanned: usize,
    pub estimated_tests: usize,
    pub supported_count: usize,
    pub partial_count: usize,
    pub unsupported_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationReport {
    pub directory: String,
    pub compatibility_score: u8,
    pub verdict: ReadinessVerdict,
    pub verdict_label: String,
    pub summary: ReportSummary,
    pub config_files: Vec<String>,
    pub findings: Vec<Finding>,
    pub next_steps: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileKind {
    Config,
    Spec,
    Helper,
    Workflow,
    PackageJson,
}

struct ScannedFile {
    path: PathBuf,
    rel_path: String,
    kind: FileKind,
}

struct FindingAccumulator {
    feature: String,
    category: FindingCategory,
    status: SupportStatus,
    message: String,
    issue: Option<String>,
    locations: BTreeSet<Location>,
}

struct ReportBuilder {
    findings: BTreeMap<String, FindingAccumulator>,
}

impl ReportBuilder {
    fn new() -> Self {
        Self {
            findings: BTreeMap::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record(
        &mut self,
        id: &str,
        feature: &str,
        category: FindingCategory,
        status: SupportStatus,
        message: &str,
        issue: Option<&str>,
        file: &str,
        line: usize,
    ) {
        let entry = self
            .findings
            .entry(id.to_string())
            .or_insert_with(|| FindingAccumulator {
                feature: feature.to_string(),
                category,
                status,
                message: message.to_string(),
                issue: issue.map(ToOwned::to_owned),
                locations: BTreeSet::new(),
            });
        if status < entry.status {
            entry.status = status;
            entry.message = message.to_string();
        }
        if entry.issue.is_none() {
            entry.issue = issue.map(ToOwned::to_owned);
        }
        entry.locations.insert(Location {
            file: file.to_string(),
            line,
        });
    }

    fn into_findings(self) -> Vec<Finding> {
        let mut out: Vec<Finding> = self
            .findings
            .into_iter()
            .map(|(id, acc)| {
                let locations: Vec<Location> = acc.locations.into_iter().collect();
                let count = locations.len();
                Finding {
                    id,
                    feature: acc.feature,
                    category: acc.category,
                    status: acc.status,
                    message: acc.message,
                    issue: acc.issue,
                    count,
                    locations,
                }
            })
            .collect();
        out.sort_by(|a, b| a.status.cmp(&b.status).then_with(|| a.id.cmp(&b.id)));
        out
    }
}

pub fn run_migrate_report(dir: Option<&str>, json_out: bool, quiet: bool) -> anyhow::Result<()> {
    let target_dir = resolve_target_dir(dir)?;
    if !target_dir.exists() {
        anyhow::bail!("directory does not exist: {}", target_dir.display());
    }
    if !target_dir.is_dir() {
        anyhow::bail!("path is not a directory: {}", target_dir.display());
    }

    let report = analyze_directory(&target_dir)?;

    if json_out {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if !quiet {
        print!("{}", format_report_human(&report));
    }
    Ok(())
}

fn resolve_target_dir(dir: Option<&str>) -> anyhow::Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    match dir {
        Some(raw) => {
            let p = PathBuf::from(raw);
            if p.is_absolute() {
                Ok(p)
            } else {
                Ok(cwd.join(p))
            }
        }
        None => Ok(cwd),
    }
}

pub fn analyze_directory(root: &Path) -> anyhow::Result<MigrationReport> {
    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let files = discover_files(&canonical_root);

    let mut builder = ReportBuilder::new();
    let mut config_files = Vec::new();
    let mut spec_files_count = 0usize;
    let mut helper_files_count = 0usize;
    let mut workflow_files_count = 0usize;
    let mut estimated_tests = 0usize;

    let mut uses_webkit = false;
    let mut https_route_locations: Vec<Location> = Vec::new();

    for file in &files {
        match file.kind {
            FileKind::Config => config_files.push(file.rel_path.clone()),
            FileKind::Spec => spec_files_count += 1,
            FileKind::Helper => helper_files_count += 1,
            FileKind::Workflow => workflow_files_count += 1,
            FileKind::PackageJson => {}
        }

        let Ok(content) = std::fs::read_to_string(&file.path) else {
            continue;
        };

        match file.kind {
            FileKind::Workflow => {
                scan_workflow(&file.rel_path, &content, &mut builder);
            }
            FileKind::PackageJson => {
                scan_package_json(&file.rel_path, &content, &mut builder);
            }
            FileKind::Config | FileKind::Spec | FileKind::Helper => {
                let stripped_lines = strip_js_comments(&content);
                if matches!(file.kind, FileKind::Spec) {
                    estimated_tests += count_tests(&stripped_lines);
                }
                scan_source_file(
                    &file.rel_path,
                    file.kind,
                    &stripped_lines,
                    &mut builder,
                    &mut uses_webkit,
                    &mut https_route_locations,
                );
            }
        }
    }

    if uses_webkit && !https_route_locations.is_empty() {
        for loc in https_route_locations {
            builder.record(
                "webkit_https_routing",
                "WebKit HTTPS network routing",
                FindingCategory::Api,
                SupportStatus::Partial,
                "WebKit `https://` `fetch`/`XHR` routing falls back to the JS wrapper (`CONNECT` tunnels pass through transparently on macOS 14+).",
                None,
                &loc.file,
                loc.line,
            );
        }
    }

    let findings = builder.into_findings();
    let supported_count = findings
        .iter()
        .filter(|f| f.status == SupportStatus::Supported)
        .count();
    let partial_count = findings
        .iter()
        .filter(|f| f.status == SupportStatus::Partial)
        .count();
    let unsupported_count = findings
        .iter()
        .filter(|f| f.status == SupportStatus::Unsupported)
        .count();

    let compatibility_score = compute_score(supported_count, partial_count, unsupported_count);
    let verdict = compute_verdict(compatibility_score, partial_count, unsupported_count);
    let next_steps = build_next_steps(&findings, !config_files.is_empty(), spec_files_count);

    let total_files_scanned =
        config_files.len() + spec_files_count + helper_files_count + workflow_files_count;

    Ok(MigrationReport {
        directory: canonical_root.to_string_lossy().to_string(),
        compatibility_score,
        verdict,
        verdict_label: verdict.label().to_string(),
        summary: ReportSummary {
            config_files: config_files.len(),
            spec_files: spec_files_count,
            helper_files: helper_files_count,
            workflow_files: workflow_files_count,
            total_files_scanned,
            estimated_tests,
            supported_count,
            partial_count,
            unsupported_count,
        },
        config_files,
        findings,
        next_steps,
    })
}

fn is_playwright_config_filename(name: &str) -> bool {
    if CONFIG_FILENAMES.contains(&name) {
        return true;
    }
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    if !matches!(ext, "ts" | "js" | "mjs" | "cjs") {
        return false;
    }
    let Some(prefix) = stem.strip_suffix(".config") else {
        return false;
    };
    prefix == "playwright"
        || prefix.starts_with("playwright.")
        || prefix.starts_with("playwright-")
        || prefix.starts_with("playwright_")
        || prefix == "playright"
        || prefix.starts_with("playright.")
        || prefix.starts_with("playright-")
        || prefix.starts_with("playright_")
}

fn collect_config_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<(PathBuf, bool)> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let ft = e.file_type().ok()?;
            if ft.is_symlink() {
                return None;
            }
            Some((e.path(), ft.is_dir()))
        })
        .collect();
    items.sort_by(|a, b| a.0.cmp(&b.0));
    for (path, is_dir) in items {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_dir {
            if SKIPPED_DIRS.contains(&name) {
                continue;
            }
            collect_config_files(&path, out);
        } else if is_playwright_config_filename(name) {
            out.push(path);
        }
    }
}

fn discover_files(root: &Path) -> Vec<ScannedFile> {
    let mut config_paths = Vec::new();
    collect_config_files(root, &mut config_paths);
    let (mut spec_dirs, mut helper_dirs) = extract_configured_test_dirs(root, &config_paths);
    spec_dirs.sort();
    spec_dirs.dedup();
    helper_dirs.sort();
    helper_dirs.dedup();
    let restrict_to_test_dirs = !spec_dirs.is_empty();

    let mut out = Vec::new();
    walk_dir(
        root,
        root,
        &spec_dirs,
        &helper_dirs,
        restrict_to_test_dirs,
        false,
        false,
        &mut out,
    );
    out.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    out
}

/// Returns `(spec_dirs, helper_dirs)` canonicalized and constrained strictly within `root`.
/// `spec_dirs` governs which directories can yield `FileKind::Spec` when configs are present;
/// `helper_dirs` only contains strict subdirectories of `root` so `testDir: '.'` never scans
/// unrelated application files under `src/` as Playwright helpers.
fn extract_configured_test_dirs(
    root: &Path,
    config_paths: &[PathBuf],
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut spec_dirs = Vec::new();
    let mut helper_dirs = Vec::new();
    let mut push_checked = |path: &Path, allow_as_helper: bool| {
        if std::fs::symlink_metadata(path)
            .is_ok_and(|m| m.file_type().is_symlink() || !m.is_dir())
        {
            return;
        }
        let Ok(canon) = std::fs::canonicalize(path) else {
            return;
        };
        if !canon.starts_with(&canonical_root) {
            return;
        }
        spec_dirs.push(canon.clone());
        if allow_as_helper && canon != canonical_root {
            helper_dirs.push(canon);
        }
    };

    for cfg_path in config_paths {
        let Ok(content) = std::fs::read_to_string(cfg_path) else {
            continue;
        };
        let cfg_dir = cfg_path.parent().unwrap_or(root);
        let mut found_in_cfg = false;
        for line in strip_js_comments(&content) {
            if let Some(raw_dir) = extract_quoted_value_after_key(&line, "testDir") {
                let trimmed = raw_dir.trim().trim_start_matches("./");
                let is_dot = trimmed.is_empty() || trimmed == ".";
                let resolved = if is_dot {
                    cfg_dir.to_path_buf()
                } else {
                    cfg_dir.join(trimmed)
                };
                push_checked(&resolved, !is_dot);
                found_in_cfg = true;
            }
        }
        if !found_in_cfg {
            // Config without explicit testDir: prefer conventional Playwright dirs when present,
            // otherwise keep `cfg_dir` in `spec_dirs` so monorepo sibling configs are not dropped.
            let mut found_conventional = false;
            for sub in ["e2e", "tests"] {
                let candidate = cfg_dir.join(sub);
                if std::fs::symlink_metadata(&candidate)
                    .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
                {
                    push_checked(&candidate, true);
                    found_conventional = true;
                }
            }
            if !found_conventional {
                push_checked(cfg_dir, false);
            }
        }
    }
    (spec_dirs, helper_dirs)
}

fn extract_quoted_value_after_key(line: &str, key: &str) -> Option<String> {
    let idx = find_identifier(line, key)?;
    let rest = line[idx + key.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let quote = rest.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let inner = &rest[quote.len_utf8()..];
    let end = inner.find(quote)?;
    Some(inner[..end].to_string())
}

#[allow(clippy::too_many_arguments)]
fn walk_dir(
    root: &Path,
    dir: &Path,
    spec_dirs: &[PathBuf],
    helper_dirs: &[PathBuf],
    restrict_to_test_dirs: bool,
    in_spec_dir: bool,
    in_helper_dir: bool,
    out: &mut Vec<ScannedFile>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let dir_canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let dir_allows_specs = in_spec_dir
        || spec_dirs
            .iter()
            .any(|d| d == &dir_canon || dir_canon.starts_with(d));
    let dir_allows_helpers = in_helper_dir
        || helper_dirs
            .iter()
            .any(|d| d == &dir_canon || dir_canon.starts_with(d));

    let mut items: Vec<(PathBuf, bool)> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let ft = e.file_type().ok()?;
            if ft.is_symlink() {
                return None;
            }
            Some((e.path(), ft.is_dir()))
        })
        .collect();
    items.sort_by(|a, b| a.0.cmp(&b.0));

    for (path, is_dir) in items {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_dir {
            if SKIPPED_DIRS.contains(&name) {
                continue;
            }
            let child_is_spec_dir = dir_allows_specs
                || (!restrict_to_test_dirs && DEFAULT_TEST_DIR_NAMES.contains(&name));
            let child_is_helper_dir = dir_allows_helpers
                || (!restrict_to_test_dirs && DEFAULT_TEST_DIR_NAMES.contains(&name));
            walk_dir(
                root,
                &path,
                spec_dirs,
                helper_dirs,
                restrict_to_test_dirs,
                child_is_spec_dir,
                child_is_helper_dir,
                out,
            );
            continue;
        }

        let rel_path = relative_slash_path(root, &path);

        if is_playwright_config_filename(name) {
            out.push(ScannedFile {
                path,
                rel_path,
                kind: FileKind::Config,
            });
            continue;
        }

        if name == "package.json" && dir == root {
            out.push(ScannedFile {
                path,
                rel_path,
                kind: FileKind::PackageJson,
            });
            continue;
        }

        if is_github_workflow(&rel_path) {
            out.push(ScannedFile {
                path,
                rel_path,
                kind: FileKind::Workflow,
            });
            continue;
        }

        if is_spec_file(name) && (!restrict_to_test_dirs || dir_allows_specs) {
            out.push(ScannedFile {
                path,
                rel_path,
                kind: FileKind::Spec,
            });
        } else if dir_allows_helpers && is_js_ts_file(name) {
            out.push(ScannedFile {
                path,
                rel_path,
                kind: FileKind::Helper,
            });
        }
    }
}

fn relative_slash_path(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.to_string_lossy().replace('\\', "/")
}

fn is_github_workflow(rel_path: &str) -> bool {
    rel_path.starts_with(".github/workflows/")
        && (rel_path.ends_with(".yml") || rel_path.ends_with(".yaml"))
}

fn is_js_ts_file(name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    JS_TS_EXTENSIONS.contains(&ext)
}

fn is_spec_file(name: &str) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    if !JS_TS_EXTENSIONS.contains(&ext) {
        return false;
    }
    stem.ends_with(".spec")
        || stem.ends_with(".test")
        || stem.ends_with(".setup")
        || stem.ends_with(".teardown")
}

fn strip_js_comments(source: &str) -> Vec<String> {
    let chars: Vec<char> = source.chars().collect();
    let len = chars.len();
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut i = 0usize;
    let mut in_block_comment = false;
    let mut in_quote: Option<char> = None;

    while i < len {
        let ch = chars[i];
        if in_block_comment {
            if ch == '\n' {
                lines.push(std::mem::take(&mut current));
                i += 1;
            } else if ch == '*' && i + 1 < len && chars[i + 1] == '/' {
                in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }

        if let Some(q) = in_quote {
            if ch == '\n' {
                lines.push(std::mem::take(&mut current));
                if q != '`' {
                    in_quote = None;
                }
                i += 1;
            } else if ch == '\\' && i + 1 < len {
                current.push(ch);
                current.push(chars[i + 1]);
                i += 2;
            } else {
                current.push(ch);
                if ch == q {
                    in_quote = None;
                }
                i += 1;
            }
            continue;
        }

        if ch == '\n' {
            lines.push(std::mem::take(&mut current));
            i += 1;
            continue;
        }

        if ch == '/' && i + 1 < len {
            let next = chars[i + 1];
            if next == '/' {
                while i < len && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            if next == '*' {
                in_block_comment = true;
                i += 2;
                continue;
            }
        }

        if ch == '\'' || ch == '"' || ch == '`' {
            in_quote = Some(ch);
        }
        current.push(ch);
        i += 1;
    }

    if !current.is_empty() || source.ends_with('\n') {
        lines.push(current);
    }
    lines
}

fn is_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '$'
}

fn find_identifier(line: &str, ident: &str) -> Option<usize> {
    let mut offset = 0usize;
    while let Some(pos) = line[offset..].find(ident) {
        let abs = offset + pos;
        let before_ok = line[..abs]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ident_char(c));
        let after_idx = abs + ident.len();
        let after_ok = line[after_idx..]
            .chars()
            .next()
            .is_none_or(|c| !is_ident_char(c));
        if before_ok && after_ok {
            return Some(abs);
        }
        offset = abs + ident.len();
    }
    None
}

fn contains_call(line: &str, name: &str) -> bool {
    let mut offset = 0usize;
    while let Some(pos) = line[offset..].find(name) {
        let abs = offset + pos;
        let before_ok = line[..abs]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ident_char(c));
        let rest = line[abs + name.len()..].trim_start();
        if before_ok && (rest.starts_with('(') || rest.starts_with('<')) {
            return true;
        }
        offset = abs + name.len();
    }
    false
}

fn contains_quoted(line: &str, needle: &str) -> bool {
    let single = format!("'{needle}'");
    let double = format!("\"{needle}\"");
    line.contains(&single) || line.contains(&double)
}

fn count_tests(lines: &[String]) -> usize {
    let mut count = 0usize;
    for line in lines {
        let trimmed = line.trim_start();
        let is_test_decl = trimmed.starts_with("test(")
            || trimmed.starts_with("test (")
            || trimmed.starts_with("test.only(")
            || trimmed.starts_with("test.fixme(")
            || trimmed.starts_with("test.fail(")
            || (trimmed.starts_with("test.skip(") && has_test_callback(trimmed));
        if is_test_decl {
            count += 1;
        }
    }
    count
}

fn has_test_callback(line: &str) -> bool {
    line.contains("=>") || line.contains("function")
}

fn scan_package_json(rel_path: &str, content: &str, builder: &mut ReportBuilder) {
    for (idx, line) in content.lines().enumerate() {
        let line_no = idx + 1;
        if line.contains("@playwright/experimental-ct") {
            builder.record(
                "import_experimental_ct",
                "@playwright/experimental-ct-*",
                FindingCategory::Import,
                SupportStatus::Unsupported,
                "Component testing (`@playwright/experimental-ct-*`) is not yet supported.",
                Some("#75"),
                rel_path,
                line_no,
            );
        }
    }
}

fn scan_workflow(rel_path: &str, content: &str, builder: &mut ReportBuilder) {
    let lower = content.to_ascii_lowercase();
    let has_unix_runner = lower.contains("ubuntu-") || lower.contains("macos-");
    let has_playwright_ref = lower.contains("playwright") || lower.contains("playright");
    if !has_playwright_ref {
        return;
    }

    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            continue;
        }
        let line_lower = trimmed.to_ascii_lowercase();
        let has_windows = line_lower.contains("windows-latest")
            || line_lower.contains("windows-2022")
            || line_lower.contains("windows-2019")
            || line_lower.contains("windows-2025");
        if has_windows {
            let status = if has_unix_runner {
                SupportStatus::Partial
            } else {
                SupportStatus::Unsupported
            };
            let msg = if has_unix_runner {
                "CI matrix includes Windows runners, which are not yet supported (macOS and Linux runners are supported)."
            } else {
                "Windows-only CI workflow detected; PlayRight currently supports macOS and Linux only."
            };
            builder.record(
                "platform_windows_ci",
                "Windows CI runner",
                FindingCategory::Platform,
                status,
                msg,
                Some("#85"),
                rel_path,
                idx + 1,
            );
        }
    }
}

fn scan_source_file(
    rel_path: &str,
    kind: FileKind,
    lines: &[String],
    builder: &mut ReportBuilder,
    uses_webkit: &mut bool,
    https_route_locations: &mut Vec<Location>,
) {
    let is_config = kind == FileKind::Config;

    for (idx, line) in lines.iter().enumerate() {
        let line_no = idx + 1;
        if line.trim().is_empty() {
            continue;
        }

        // --- Imports ---
        if line.contains("@playwright/experimental-ct") {
            builder.record(
                "import_experimental_ct",
                "@playwright/experimental-ct-*",
                FindingCategory::Import,
                SupportStatus::Unsupported,
                "Component testing (`@playwright/experimental-ct-*`) is not yet supported.",
                Some("#75"),
                rel_path,
                line_no,
            );
        }
        if contains_quoted(line, "@playwright/test") {
            builder.record(
                "import_playwright_test",
                "@playwright/test imports",
                FindingCategory::Import,
                SupportStatus::Supported,
                "Drop-in supported — `playright test` executes `@playwright/test` imports directly without rewriting.",
                None,
                rel_path,
                line_no,
            );
        }
        if contains_quoted(line, "@crewkit/playright") {
            builder.record(
                "import_crewkit_playright",
                "@crewkit/playright imports",
                FindingCategory::Import,
                SupportStatus::Supported,
                "Native PlayRight SDK import.",
                None,
                rel_path,
                line_no,
            );
        }
        if contains_quoted(line, "playwright-core") || contains_quoted(line, "playwright") {
            builder.record(
                "import_playwright_core",
                "Direct `playwright` / `playwright-core` import",
                FindingCategory::Import,
                SupportStatus::Partial,
                "Direct programmatic `playwright` / `playwright-core` imports require the Playwright package; prefer `@playwright/test` or `@crewkit/playright` fixtures for `playright test`.",
                None,
                rel_path,
                line_no,
            );
        }

        // --- Engines ---
        if contains_quoted(line, "Desktop Firefox")
            || line.contains("browserName: 'firefox'")
            || line.contains("browserName: \"firefox\"")
            || line.contains("firefox.launch")
            || (line.contains("import") && find_identifier(line, "firefox").is_some())
        {
            builder.record(
                "engine_firefox",
                "Firefox browser engine",
                FindingCategory::Engine,
                SupportStatus::Unsupported,
                "Firefox engine is not yet supported (`Desktop Firefox` preset falls back to Chromium).",
                Some("#86"),
                rel_path,
                line_no,
            );
        }
        if contains_quoted(line, "Desktop Chrome")
            || contains_quoted(line, "Desktop Edge")
            || line.contains("browserName: 'chromium'")
            || line.contains("browserName: \"chromium\"")
            || line.contains("chromium.launch(")
        {
            builder.record(
                "engine_chromium",
                "Chromium browser engine",
                FindingCategory::Engine,
                SupportStatus::Supported,
                "Supported on macOS and Linux via `chrome-headless-shell` (or system Chrome/Chromium).",
                None,
                rel_path,
                line_no,
            );
        }
        if contains_quoted(line, "Desktop Safari")
            || line.contains("browserName: 'webkit'")
            || line.contains("browserName: \"webkit\"")
            || line.contains("webkit.launch(")
            || (is_config && (line.contains("devices['iPhone") || line.contains("devices[\"iPhone") || line.contains("devices['iPad") || line.contains("devices[\"iPad")))
        {
            *uses_webkit = true;
            builder.record(
                "engine_webkit",
                "WebKit browser engine",
                FindingCategory::Engine,
                SupportStatus::Supported,
                "Supported natively on macOS (`WKWebView`); unavailable on Linux.",
                None,
                rel_path,
                line_no,
            );
        }

        // --- Unsupported / Backlog APIs ---
        if line.contains(".launchServer(") {
            builder.record(
                "api_launch_server",
                "browserType.launchServer()",
                FindingCategory::Api,
                SupportStatus::Unsupported,
                "Remote browser server (`launchServer`) is not supported.",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains("chromium.connect(")
            || line.contains("webkit.connect(")
            || line.contains("firefox.connect(")
            || line.contains("browserType.connect(")
        {
            builder.record(
                "api_browser_connect",
                "browserType.connect()",
                FindingCategory::Api,
                SupportStatus::Unsupported,
                "Remote `browserType.connect()` is not supported.",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains(".connectOverCDP(") {
            builder.record(
                "api_connect_over_cdp",
                "chromium.connectOverCDP()",
                FindingCategory::Api,
                SupportStatus::Unsupported,
                "`connectOverCDP()` is not supported; PlayRight manages its own shared Chromium daemon.",
                None,
                rel_path,
                line_no,
            );
        }
        if find_identifier(line, "_android").is_some() || line.contains("android.devices(") {
            builder.record(
                "api_android",
                "Android automation (`_android`)",
                FindingCategory::Platform,
                SupportStatus::Unsupported,
                "Playwright Android automation is not supported.",
                None,
                rel_path,
                line_no,
            );
        }
        if find_identifier(line, "_electron").is_some() || line.contains("electron.launch(") {
            builder.record(
                "api_electron",
                "Electron automation (`_electron`)",
                FindingCategory::Platform,
                SupportStatus::Unsupported,
                "Playwright Electron automation is not supported.",
                None,
                rel_path,
                line_no,
            );
        }

        // --- Partial / Caveat APIs ---
        if line.contains(".pdf(") {
            builder.record(
                "api_page_pdf",
                "page.pdf()",
                FindingCategory::Api,
                SupportStatus::Partial,
                "`page.pdf()` is Chromium-only (WebKit rejects with `UnsupportedByEngine`).",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains(".newBrowserCDPSession(")
            || line.contains(".startTracing(")
            || line.contains(".stopTracing(")
        {
            builder.record(
                "api_browser_cdp",
                "Browser-level CDP (`newBrowserCDPSession` / `startTracing`)",
                FindingCategory::Api,
                SupportStatus::Partial,
                "Browser-level CDP sessions and tracing are Chromium-only (WebKit rejects with `UnsupportedByEngine`).",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains(".newCDPSession(") {
            builder.record(
                "api_page_cdp_session",
                "context.newCDPSession()",
                FindingCategory::Api,
                SupportStatus::Partial,
                "`context.newCDPSession(page)` is Chromium-only (WebKit rejects with `UnsupportedByEngine`).",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains(".launchPersistentContext(") {
            builder.record(
                "api_persistent_context",
                "launchPersistentContext()",
                FindingCategory::Api,
                SupportStatus::Partial,
                "`launchPersistentContext()` is not directly supported; use `storageState` or `playright auth` profiles instead.",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains("scope: 'worker'") || line.contains("scope: \"worker\"") {
            builder.record(
                "fixture_worker_scope",
                "Worker-scoped fixtures (`scope: 'worker'`)",
                FindingCategory::Fixture,
                SupportStatus::Partial,
                "`scope: 'worker'` fixtures are currently set up per test rather than shared across tests in a worker.",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains(".clock.") {
            builder.record(
                "api_clock",
                "Clock API (`page.clock` / `context.clock`)",
                FindingCategory::Api,
                SupportStatus::Partial,
                "`clock` applies to open top documents and documents loaded after `install()`; already-loaded iframes keep the real clock.",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains("expect(") && line.contains(".rejects") {
            builder.record(
                "assertion_rejects",
                "expect(...).rejects",
                FindingCategory::Assertion,
                SupportStatus::Partial,
                "Verify `expect(...).rejects` chains match your expected async rejection behavior.",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains("test.skip(") && !has_test_callback(line) {
            let trimmed = line.trim_start();
            let indented = line.len() > trimmed.len();
            if indented || trimmed.starts_with("test.skip(") {
                builder.record(
                    "runner_conditional_skip",
                    "Conditional `test.skip(...)`",
                    FindingCategory::Fixture,
                    SupportStatus::Partial,
                    "Conditional `test.skip(...)` inside a test body or describe block — verify skip scoping matches Playwright expectations.",
                    None,
                    rel_path,
                    line_no,
                );
            }
        }
        if line.contains("test.slow(") {
            builder.record(
                "runner_test_slow",
                "test.slow()",
                FindingCategory::Fixture,
                SupportStatus::Partial,
                "`test.slow()` at file or `describe` level applies to tests declared after it in that scope.",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains(".route(") && line.contains("https://") {
            https_route_locations.push(Location {
                file: rel_path.to_string(),
                line: line_no,
            });
        }

        // --- Supported APIs ---
        if line.contains(".getByRole(")
            || line.contains(".getByText(")
            || line.contains(".getByLabel(")
            || line.contains(".getByPlaceholder(")
            || line.contains(".getByAltText(")
            || line.contains(".getByTitle(")
            || line.contains(".getByTestId(")
            || line.contains(".locator(")
        {
            builder.record(
                "api_locators",
                "Locators (`locator`, `getByRole`, `getByTestId`, ...)",
                FindingCategory::Api,
                SupportStatus::Supported,
                "Full locator and filter parity across Chromium and WebKit.",
                None,
                rel_path,
                line_no,
            );
        }
        if contains_call(line, "expect")
            || line.contains("expect.soft(")
            || line.contains("expect.poll(")
            || line.contains(".toMatchAriaSnapshot(")
            || line.contains(".toHaveScreenshot(")
            || line.contains(".toMatchScreenshot(")
        {
            builder.record(
                "api_assertions",
                "Assertions (`expect`, web-first & generic matchers)",
                FindingCategory::Assertion,
                SupportStatus::Supported,
                "Full web-first, ARIA, screenshot, soft/poll, and generic matcher parity.",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains(".exposeFunction(") || line.contains(".exposeBinding(") {
            builder.record(
                "api_expose_function",
                "exposeFunction() / exposeBinding()",
                FindingCategory::Api,
                SupportStatus::Supported,
                "Supported on both `page` and `context` across Chromium and WebKit.",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains(".routeFromHAR(") || find_identifier(line, "recordHar").is_some() {
            builder.record(
                "api_har",
                "HAR replay & recording (`routeFromHAR` / `recordHar`)",
                FindingCategory::Api,
                SupportStatus::Supported,
                "HAR 1.2 replay and recording (`.har` and `.zip`) supported across Chromium and WebKit.",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains(".routeWebSocket(") {
            builder.record(
                "api_route_websocket",
                "WebSocket interception (`routeWebSocket`)",
                FindingCategory::Api,
                SupportStatus::Supported,
                "Dual-engine WebSocket interception supported on `page` and `context`.",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains(".route(")
            || line.contains(".unroute(")
            || line.contains(".waitForRequest(")
            || line.contains(".waitForResponse(")
        {
            builder.record(
                "api_network_routing",
                "Network interception (`route`, `unroute`, `waitForRequest/Response`)",
                FindingCategory::Api,
                SupportStatus::Supported,
                "Supported on Chromium (CDP) and macOS 14+ WebKit (native per-context loopback proxy).",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains(".frameLocator(")
            || line.contains(".frames(")
            || line.contains(".frame(")
            || line.contains(".contentFrame(")
            || line.contains(".mainFrame(")
        {
            builder.record(
                "api_frames",
                "Frames (`frameLocator`, `frames`, `frame`, `contentFrame`)",
                FindingCategory::Api,
                SupportStatus::Supported,
                "Same-origin and cross-origin iframe traversal and live lifecycle events supported.",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains(".evaluateHandle(")
            || line.contains(".elementHandle(")
            || line.contains(".elementHandles(")
            || find_identifier(line, "JSHandle").is_some()
            || find_identifier(line, "ElementHandle").is_some()
        {
            builder.record(
                "api_handles",
                "Remote handles (`JSHandle`, `ElementHandle`, `evaluateHandle`)",
                FindingCategory::Api,
                SupportStatus::Supported,
                "Full remote `JSHandle` and `ElementHandle` lifecycle across Chromium and WebKit.",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains(".tracing.")
            || (is_config && find_identifier(line, "trace").is_some() && line.contains(':'))
        {
            builder.record(
                "api_tracing",
                "Tracing (`context.tracing`, `use.trace`)",
                FindingCategory::Api,
                SupportStatus::Supported,
                "Playwright Trace Viewer v7 `.zip` archives and local `playright show-trace` supported.",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains(".video(")
            || find_identifier(line, "recordVideo").is_some()
            || (is_config && find_identifier(line, "video").is_some() && line.contains(':'))
        {
            builder.record(
                "api_video",
                "Video recording (`page.video()`, `use.video`, `recordVideo`)",
                FindingCategory::Api,
                SupportStatus::Supported,
                "Dual-engine `.webm` video recording supported across Chromium and WebKit.",
                None,
                rel_path,
                line_no,
            );
        }
        if find_identifier(line, "javaScriptEnabled").is_some() {
            builder.record(
                "config_js_enabled",
                "use.javaScriptEnabled",
                FindingCategory::Config,
                SupportStatus::Supported,
                "`use.javaScriptEnabled` is supported on Chromium and WebKit.",
                None,
                rel_path,
                line_no,
            );
        }
        if find_identifier(line, "storageState").is_some() {
            builder.record(
                "api_storage_state",
                "storageState (cookies, localStorage, IndexedDB)",
                FindingCategory::Api,
                SupportStatus::Supported,
                "`storageState` save/restore (including optional `indexedDB: true`) supported.",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains(".addLocatorHandler(") {
            builder.record(
                "api_locator_handler",
                "page.addLocatorHandler()",
                FindingCategory::Api,
                SupportStatus::Supported,
                "`addLocatorHandler` / `removeLocatorHandler` supported.",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains(".pause(") {
            builder.record(
                "api_page_pause",
                "page.pause() interactive debugging",
                FindingCategory::Api,
                SupportStatus::Supported,
                "`page.pause()` interactive debugging supported (use with `playright test --debug`).",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains(".emulateMedia(") {
            builder.record(
                "api_emulate_media",
                "page.emulateMedia()",
                FindingCategory::Api,
                SupportStatus::Supported,
                "`emulateMedia` (`media`, `colorScheme`, `reducedMotion`, `forcedColors`, `contrast`) supported.",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains("request.get(")
            || line.contains("request.post(")
            || line.contains("request.put(")
            || line.contains("request.delete(")
            || line.contains("request.patch(")
            || line.contains("request.fetch(")
            || line.contains("request.newContext(")
        {
            builder.record(
                "api_request_context",
                "API testing (`request` fixture / `APIRequestContext`)",
                FindingCategory::Api,
                SupportStatus::Supported,
                "`request` fixture, `page.request`, `context.request`, and `request.newContext()` supported.",
                None,
                rel_path,
                line_no,
            );
        }

        // --- Config & Reporters ---
        if is_config {
            if contains_call(line, "defineConfig") {
                builder.record(
                    "config_define_config",
                    "defineConfig() configuration",
                    FindingCategory::Config,
                    SupportStatus::Supported,
                    "`playright test` loads `playwright.config.*` and `playright.config.*` natively.",
                    None,
                    rel_path,
                    line_no,
                );
            }
            if find_identifier(line, "fullyParallel").is_some() {
                builder.record(
                    "config_fully_parallel",
                    "fullyParallel",
                    FindingCategory::Config,
                    SupportStatus::Supported,
                    "`fullyParallel` scheduling is supported.",
                    None,
                    rel_path,
                    line_no,
                );
            }
            if (find_identifier(line, "projects").is_some()
                || find_identifier(line, "dependencies").is_some())
                && line.contains(':')
            {
                builder.record(
                    "config_projects",
                    "projects & dependencies",
                    FindingCategory::Config,
                    SupportStatus::Supported,
                    "Multi-project configs and `dependencies` (setup/teardown projects) are supported.",
                    None,
                    rel_path,
                    line_no,
                );
            }
            if find_identifier(line, "webServer").is_some() && line.contains(':') {
                builder.record(
                    "config_web_server",
                    "webServer",
                    FindingCategory::Config,
                    SupportStatus::Supported,
                    "Single and array `webServer` configs are managed and leased cleanly by `playrightd`.",
                    None,
                    rel_path,
                    line_no,
                );
            }
            if (find_identifier(line, "globalSetup").is_some()
                || find_identifier(line, "globalTeardown").is_some())
                && line.contains(':')
            {
                builder.record(
                    "config_global_hooks",
                    "globalSetup / globalTeardown",
                    FindingCategory::Config,
                    SupportStatus::Supported,
                    "`globalSetup` and `globalTeardown` lifecycle hooks are supported.",
                    None,
                    rel_path,
                    line_no,
                );
            }
            if find_identifier(line, "reporter").is_some() && line.contains(':') {
                scan_reporters_line(rel_path, line_no, line, builder);
            }
        }
    }
}

fn scan_reporters_line(
    rel_path: &str,
    line_no: usize,
    line: &str,
    builder: &mut ReportBuilder,
) {
    let supported_reporters = ["html", "blob", "junit", "json", "github", "list", "dot", "line"];
    let matched: Vec<&str> = supported_reporters
        .iter()
        .copied()
        .filter(|r| contains_quoted(line, r))
        .collect();
    if !matched.is_empty() {
        builder.record(
            "config_reporters",
            "Built-in reporters (`html`, `blob`, `junit`, `json`, `github`, `list`)",
            FindingCategory::Reporter,
            SupportStatus::Supported,
            "Built-in reporters supported (`line` prints numbered results at completion, `dot` maps to `terminal`, `html` and `blob` + `merge-reports` are built-in).",
            None,
            rel_path,
            line_no,
        );
    }
}

fn compute_score(supported: usize, partial: usize, unsupported: usize) -> u8 {
    let total_features = supported + partial + unsupported;
    if total_features == 0 {
        return 100;
    }
    if partial == 0 && unsupported == 0 {
        return 100;
    }

    let total_weight = supported * 100 + partial * 100 + unsupported * 150;
    let earned_weight = supported * 100 + partial * 65;
    let raw = ((earned_weight * 100) + (total_weight / 2)) / total_weight;
    let mut score = raw.min(100) as u8;

    if unsupported > 0 {
        score = score.min(85);
    } else if partial > 0 {
        score = score.min(95);
    }
    score
}

fn compute_verdict(score: u8, partial: usize, unsupported: usize) -> ReadinessVerdict {
    if unsupported > 0 || score < 75 {
        ReadinessVerdict::NeedsAdjustments
    } else if partial > 0 {
        ReadinessVerdict::ReadyWithMinorCaveats
    } else {
        ReadinessVerdict::DropInReady
    }
}

fn build_next_steps(
    findings: &[Finding],
    has_config: bool,
    spec_files_count: usize,
) -> Vec<String> {
    let mut steps = Vec::new();
    let has_firefox = findings.iter().any(|f| f.id == "engine_firefox");
    let has_pw_test_imports = findings.iter().any(|f| f.id == "import_playwright_test");

    if !has_config && spec_files_count == 0 {
        steps.push("playright init  # No Playwright config or spec files found in this directory".to_string());
        return steps;
    }

    steps.push("playright doctor  # Verify Chromium/WebKit and @crewkit/playright SDK".to_string());
    steps.push("playright test --list  # Confirm test discovery (works drop-in with playwright.config.*)".to_string());

    if has_firefox {
        steps.push("playright test --project chromium  # Run Chromium project while Firefox (#86) is on the backlog".to_string());
    } else {
        steps.push("playright test  # Drop-in run — existing playwright.config.* and @playwright/test imports work directly".to_string());
    }

    if has_pw_test_imports {
        steps.push("playright migrate --dry-run  # Optional: preview rewriting @playwright/test imports to @crewkit/playright".to_string());
    }

    steps
}

pub fn format_report_human(report: &MigrationReport) -> String {
    let mut out = String::new();
    out.push_str("PlayRight Migration Compatibility Report\n");
    out.push_str("========================================\n");
    out.push_str(&format!("Directory:           {}\n", report.directory));
    out.push_str(&format!(
        "Compatibility Score: {}% ({})\n",
        report.compatibility_score, report.verdict_label
    ));
    out.push_str(&format!(
        "Files Scanned:       {} ({} config, {} spec, {} helper",
        report.summary.total_files_scanned,
        report.summary.config_files,
        report.summary.spec_files,
        report.summary.helper_files,
    ));
    if report.summary.workflow_files > 0 {
        out.push_str(&format!(", {} workflow", report.summary.workflow_files));
    }
    out.push_str(")\n");
    out.push_str(&format!(
        "Estimated Tests:     {}\n",
        report.summary.estimated_tests
    ));
    out.push_str(&format!(
        "Findings:            {} supported | {} partial/caveat | {} unsupported/backlog\n",
        report.summary.supported_count,
        report.summary.partial_count,
        report.summary.unsupported_count
    ));

    if report.summary.total_files_scanned == 0 && report.findings.is_empty() {
        out.push_str("\nNo Playwright config or test files were found in this directory.\n");
    } else {
        append_section(
            &mut out,
            "Unsupported / Backlog",
            "!",
            SupportStatus::Unsupported,
            &report.findings,
            5,
        );
        append_section(
            &mut out,
            "Partial / Caveats",
            "~",
            SupportStatus::Partial,
            &report.findings,
            5,
        );
        append_section(
            &mut out,
            "Supported Features Detected",
            "+",
            SupportStatus::Supported,
            &report.findings,
            3,
        );
    }

    if !report.next_steps.is_empty() {
        out.push_str("\nNext Steps:\n");
        for step in &report.next_steps {
            out.push_str(&format!("  {step}\n"));
        }
    }

    out
}

fn append_section(
    out: &mut String,
    title: &str,
    marker: &str,
    status: SupportStatus,
    findings: &[Finding],
    max_locs: usize,
) {
    let items: Vec<&Finding> = findings.iter().filter(|f| f.status == status).collect();
    if items.is_empty() {
        return;
    }

    out.push_str(&format!("\n{title} ({}):\n", items.len()));
    for f in items {
        let issue_suffix = match &f.issue {
            Some(issue) => format!(" [issue {issue}]"),
            None => String::new(),
        };
        out.push_str(&format!(
            "  [{marker}] {} ({}x){issue_suffix}\n      {}\n",
            f.feature, f.count, f.message
        ));
        let shown: Vec<String> = f
            .locations
            .iter()
            .take(max_locs)
            .map(|l| format!("{}:{}", l.file, l.line))
            .collect();
        if !shown.is_empty() {
            let mut loc_line = format!("      at {}", shown.join(", "));
            if f.locations.len() > max_locs {
                loc_line.push_str(&format!(" (+{} more)", f.locations.len() - max_locs));
            }
            loc_line.push('\n');
            out.push_str(&loc_line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "playright-migrate-report-{tag}-{}-{nanos:x}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn write(&self, rel: &str, content: &str) {
            let full = self.0.join(rel);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).expect("create parent");
            }
            std::fs::write(full, content).expect("write file");
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn strip_comments_ignores_commented_code_and_preserves_line_numbers() {
        let src = "// firefox.launch()\n/*\npage.pdf()\n*/\nawait page.goto('https://example.com'); // inline\n";
        let lines = strip_js_comments(src);
        assert_eq!(lines[0].trim(), "");
        assert_eq!(lines[1].trim(), "");
        assert_eq!(lines[2].trim(), "");
        assert_eq!(lines[3].trim(), "");
        assert_eq!(lines[4].trim(), "await page.goto('https://example.com');");
    }

    #[test]
    fn clean_supported_suite_is_drop_in_ready() {
        let dir = TempDir::new("supported");
        dir.write(
            "playwright.config.ts",
            r#"
import { defineConfig, devices } from '@playwright/test';
export default defineConfig({
  testDir: './tests',
  fullyParallel: true,
  reporter: [['list'], ['html']],
  use: { trace: 'on-first-retry', video: 'retain-on-failure', javaScriptEnabled: true },
  projects: [
    { name: 'chromium', use: { ...devices['Desktop Chrome'] } },
  ],
  webServer: { command: 'npm run dev', url: 'http://127.0.0.1:3000' },
});
"#,
        );
        dir.write(
            "tests/app.spec.ts",
            r#"
import { test, expect } from '@playwright/test';

test('loads dashboard', async ({ page }) => {
  await page.exposeFunction('ping', () => 'pong');
  await page.routeWebSocket('/ws', (ws) => ws.connectToServer());
  await page.routeFromHAR('tests/fixtures.har');
  const frame = page.frameLocator('iframe');
  await expect(frame.getByRole('heading', { name: 'Dashboard' })).toBeVisible();
});
"#,
        );

        let report = analyze_directory(&dir.0).expect("analyze");
        assert_eq!(report.compatibility_score, 100);
        assert_eq!(report.verdict, ReadinessVerdict::DropInReady);
        assert_eq!(report.summary.config_files, 1);
        assert_eq!(report.summary.spec_files, 1);
        assert_eq!(report.summary.estimated_tests, 1);
        assert_eq!(report.summary.partial_count, 0);
        assert_eq!(report.summary.unsupported_count, 0);
        assert!(report.findings.iter().any(|f| f.id == "api_expose_function"));
        assert!(report.findings.iter().any(|f| f.id == "api_route_websocket"));
        assert!(report.findings.iter().any(|f| f.id == "api_har"));
        assert!(report.findings.iter().any(|f| f.id == "api_frames"));
        assert!(report.findings.iter().any(|f| f.id == "config_js_enabled"));
        assert!(report.findings.iter().any(|f| f.id == "config_reporters"));
    }

    #[test]
    fn detects_partial_and_unsupported_with_exact_lines_and_skips_ignored_dirs() {
        let dir = TempDir::new("mixed");
        dir.write(
            "playwright.config.ts",
            "import { defineConfig, devices } from '@playwright/test';\nexport default defineConfig({\n  projects: [\n    { name: 'firefox', use: { ...devices['Desktop Firefox'] } },\n  ],\n});\n",
        );
        dir.write(
            "tests/caveats.spec.ts",
            "import { test, expect } from '@playwright/experimental-ct-react';\n\ntest('uses pdf and cdp', async ({ page, browser }) => {\n  await page.pdf();\n  await browser.newBrowserCDPSession();\n  await expect(Promise.reject(new Error('x'))).rejects.toThrow();\n});\n",
        );
        dir.write(
            "tests/fixtures.ts",
            "export const fixture = [async ({}, use) => { await use(1); }, { scope: 'worker' }];\n",
        );
        // Should be completely skipped:
        dir.write(
            "node_modules/fake/bad.spec.ts",
            "import { _android, _electron } from 'playwright';\n",
        );
        dir.write(
            ".auth/user.spec.ts",
            "await chromium.launchServer();\n",
        );

        let report = analyze_directory(&dir.0).expect("analyze");
        assert_eq!(report.verdict, ReadinessVerdict::NeedsAdjustments);
        assert!(report.compatibility_score <= 85);
        assert_eq!(report.summary.spec_files, 1);
        assert_eq!(report.summary.helper_files, 1);

        let firefox = report
            .findings
            .iter()
            .find(|f| f.id == "engine_firefox")
            .expect("firefox finding");
        assert_eq!(firefox.status, SupportStatus::Unsupported);
        assert_eq!(firefox.issue.as_deref(), Some("#86"));
        assert_eq!(
            firefox.locations,
            vec![Location {
                file: "playwright.config.ts".to_string(),
                line: 4,
            }]
        );

        let ct = report
            .findings
            .iter()
            .find(|f| f.id == "import_experimental_ct")
            .expect("ct finding");
        assert_eq!(ct.status, SupportStatus::Unsupported);
        assert_eq!(ct.issue.as_deref(), Some("#75"));
        assert_eq!(ct.locations[0].line, 1);

        assert!(report.findings.iter().any(|f| f.id == "api_page_pdf" && f.status == SupportStatus::Partial));
        assert!(report.findings.iter().any(|f| f.id == "api_browser_cdp" && f.status == SupportStatus::Partial));
        assert!(report.findings.iter().any(|f| f.id == "fixture_worker_scope" && f.status == SupportStatus::Partial));
        assert!(report.findings.iter().any(|f| f.id == "assertion_rejects" && f.status == SupportStatus::Partial));
        // Ignored dirs must not contribute findings:
        assert!(!report.findings.iter().any(|f| f.id == "api_android"));
        assert!(!report.findings.iter().any(|f| f.id == "api_electron"));
        assert!(!report.findings.iter().any(|f| f.id == "api_launch_server"));
    }

    #[test]
    fn windows_only_workflow_is_flagged_as_unsupported_85() {
        let dir = TempDir::new("win-ci");
        dir.write(
            ".github/workflows/e2e.yml",
            "name: E2E\non: push\njobs:\n  test:\n    runs-on: windows-latest\n    steps:\n      - run: npx playwright test\n",
        );

        let report = analyze_directory(&dir.0).expect("analyze");
        let win = report
            .findings
            .iter()
            .find(|f| f.id == "platform_windows_ci")
            .expect("windows finding");
        assert_eq!(win.status, SupportStatus::Unsupported);
        assert_eq!(win.issue.as_deref(), Some("#85"));
        assert_eq!(win.locations[0].file, ".github/workflows/e2e.yml");
        assert_eq!(win.locations[0].line, 5);
    }

    #[test]
    fn scoring_and_verdict_boundaries() {
        assert_eq!(compute_score(10, 0, 0), 100);
        assert_eq!(compute_verdict(100, 0, 0), ReadinessVerdict::DropInReady);

        let partial_score = compute_score(10, 1, 0);
        assert!((90..=95).contains(&partial_score));
        assert_eq!(
            compute_verdict(partial_score, 1, 0),
            ReadinessVerdict::ReadyWithMinorCaveats
        );

        let unsup_score = compute_score(10, 0, 1);
        assert!(unsup_score <= 85);
        assert_eq!(
            compute_verdict(unsup_score, 0, 1),
            ReadinessVerdict::NeedsAdjustments
        );
    }
}
