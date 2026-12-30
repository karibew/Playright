use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Maximum file size read by the static compatibility scanner (2 MiB).
pub const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum directory recursion depth relative to the scan root.
pub const MAX_WALK_DEPTH: usize = 32;
/// Maximum number of files discovered/scanned in a single compatibility run.
pub const MAX_SCANNED_FILES: usize = 10_000;

/// Supported Playwright method options mirrored from `packages/test/src/optionGuard.ts`
/// (`SUPPORTED_OPTIONS`), including `defaultBrowserType` on `browser.newContext`.
const SUPPORTED_METHOD_OPTIONS: &[(&str, &[&str])] = &[
    (
        "browserType.launch",
        &[
            "headless",
            "channel",
            "executablePath",
            "args",
            "devtools",
            "env",
            "timeout",
            "slowMo",
            "ignoreDefaultArgs",
            "proxy",
        ],
    ),
    (
        "browserType.launchPersistentContext",
        &[
            "headless",
            "channel",
            "executablePath",
            "args",
            "devtools",
            "env",
            "timeout",
            "slowMo",
            "ignoreDefaultArgs",
            "proxy",
            "viewport",
            "deviceScaleFactor",
            "colorScheme",
            "reducedMotion",
            "forcedColors",
            "contrast",
            "locale",
            "timezoneId",
            "offline",
            "geolocation",
            "userAgent",
            "isMobile",
            "hasTouch",
            "httpCredentials",
            "javaScriptEnabled",
            "permissions",
            "acceptDownloads",
            "extraHTTPHeaders",
            "ignoreHTTPSErrors",
            "baseURL",
            "recordVideo",
            "recordHar",
            "actionTimeout",
            "navigationTimeout",
        ],
    ),
    (
        "browserType.launchServer",
        &[
            "headless",
            "channel",
            "executablePath",
            "args",
            "devtools",
            "env",
            "timeout",
            "ignoreDefaultArgs",
            "proxy",
            "host",
            "port",
            "wsPath",
        ],
    ),
    ("browserType.connect", &["headers", "slowMo", "timeout"]),
    (
        "browserType.connectOverCDP",
        &["endpointURL", "headers", "slowMo", "timeout", "isLocal"],
    ),
    (
        "request.newContext",
        &[
            "baseURL",
            "extraHTTPHeaders",
            "ignoreHTTPSErrors",
            "storageState",
            "timeout",
            "proxy",
            "httpCredentials",
            "userAgent",
            "maxRedirects",
            "failOnStatusCode",
            "clientCertificates",
        ],
    ),
    (
        "browser.newContext",
        &[
            "engine",
            "defaultBrowserType",
            "viewport",
            "deviceScaleFactor",
            "colorScheme",
            "reducedMotion",
            "forcedColors",
            "contrast",
            "locale",
            "timezoneId",
            "offline",
            "geolocation",
            "userAgent",
            "isMobile",
            "hasTouch",
            "httpCredentials",
            "javaScriptEnabled",
            "permissions",
            "acceptDownloads",
            "proxy",
            "extraHTTPHeaders",
            "ignoreHTTPSErrors",
            "storageState",
            "baseURL",
            "recordVideo",
            "recordHar",
            "actionTimeout",
            "navigationTimeout",
            "as",
            "serviceWorkers",
            "bypassCSP",
            "strictSelectors",
        ],
    ),
    ("context.clearCookies", &["name", "domain", "path"]),
    ("context.grantPermissions", &["origin"]),
    ("context.route", &["times"]),
    (
        "context.routeFromHAR",
        &["url", "notFound", "update", "updateMode", "updateContent"],
    ),
    ("context.storageState", &["path", "indexedDB"]),
    ("clock.install", &["time"]),
    ("page.route", &["times"]),
    (
        "page.routeFromHAR",
        &["url", "notFound", "update", "updateMode", "updateContent"],
    ),
    ("page.goto", &["waitUntil", "timeout", "referer"]),
    ("page.reload", &["waitUntil", "timeout"]),
    ("page.goBack", &["waitUntil", "timeout"]),
    ("page.goForward", &["waitUntil", "timeout"]),
    ("page.setContent", &["waitUntil", "timeout"]),
    (
        "page.emulateMedia",
        &["media", "colorScheme", "reducedMotion", "forcedColors", "contrast"],
    ),
    ("page.waitForURL", &["timeout", "waitUntil"]),
    ("page.waitForSelector", &["state", "timeout", "strict"]),
    ("page.waitForRequest", &["timeout"]),
    ("page.waitForResponse", &["timeout"]),
    (
        "page.screenshot",
        &[
            "path",
            "fullPage",
            "type",
            "quality",
            "clip",
            "omitBackground",
            "animations",
            "mask",
            "maskColor",
            "caret",
            "scale",
            "style",
            "timeout",
        ],
    ),
    ("frame.goto", &["waitUntil", "timeout", "referer"]),
    ("frame.waitForSelector", &["state", "timeout", "strict"]),
    (
        "route.fulfill",
        &["status", "headers", "contentType", "body", "json", "response"],
    ),
    ("route.continue", &["url", "method", "headers", "postData"]),
    ("route.fallback", &["url", "method", "headers", "postData"]),
    (
        "route.fetch",
        &["url", "method", "headers", "postData", "maxRedirects", "timeout"],
    ),
    (
        "locator.filter",
        &["hasText", "hasNotText", "has", "hasNot", "visible"],
    ),
    (
        "locator.getByRole",
        &[
            "checked",
            "disabled",
            "exact",
            "expanded",
            "includeHidden",
            "level",
            "name",
            "pressed",
            "selected",
        ],
    ),
    ("locator.getByText", &["exact"]),
    ("locator.getByLabel", &["exact"]),
    ("locator.getByPlaceholder", &["exact"]),
    ("locator.getByAltText", &["exact"]),
    ("locator.getByTitle", &["exact"]),
    (
        "locator.click",
        &[
            "button",
            "clickCount",
            "delay",
            "force",
            "modifiers",
            "noWaitAfter",
            "position",
            "timeout",
            "trial",
        ],
    ),
    (
        "locator.dblclick",
        &[
            "button",
            "delay",
            "force",
            "modifiers",
            "noWaitAfter",
            "position",
            "timeout",
            "trial",
        ],
    ),
    (
        "locator.hover",
        &["force", "modifiers", "noWaitAfter", "position", "timeout", "trial"],
    ),
    (
        "locator.tap",
        &["force", "modifiers", "noWaitAfter", "position", "timeout", "trial"],
    ),
    (
        "locator.check",
        &["force", "noWaitAfter", "position", "timeout", "trial"],
    ),
    (
        "locator.uncheck",
        &["force", "noWaitAfter", "position", "timeout", "trial"],
    ),
    (
        "locator.setChecked",
        &["force", "noWaitAfter", "position", "timeout", "trial"],
    ),
    ("locator.fill", &["force", "noWaitAfter", "timeout"]),
    ("locator.clear", &["timeout"]),
    ("locator.press", &["noWaitAfter", "timeout"]),
    ("locator.pressSequentially", &["delay", "timeout"]),
    ("locator.type", &["delay", "noWaitAfter", "timeout"]),
    ("locator.selectOption", &["force", "noWaitAfter", "timeout"]),
    ("locator.setInputFiles", &["noWaitAfter", "timeout"]),
    ("locator.focus", &["timeout"]),
    ("locator.blur", &["timeout"]),
    ("locator.selectText", &["force", "timeout"]),
    ("locator.scrollIntoViewIfNeeded", &["timeout"]),
    ("locator.dispatchEvent", &["timeout"]),
    ("locator.waitFor", &["state", "timeout"]),
    (
        "locator.screenshot",
        &[
            "path",
            "type",
            "quality",
            "omitBackground",
            "animations",
            "mask",
            "maskColor",
            "caret",
            "scale",
            "style",
            "timeout",
        ],
    ),
    (
        "locator.dragTo",
        &[
            "force",
            "noWaitAfter",
            "sourcePosition",
            "targetPosition",
            "timeout",
            "trial",
        ],
    ),
    ("expect.toBeVisible", &["visible", "timeout"]),
    ("expect.toBeHidden", &["timeout"]),
    ("expect.toBeEnabled", &["enabled", "timeout"]),
    ("expect.toBeDisabled", &["timeout"]),
    ("expect.toBeChecked", &["checked", "timeout"]),
    ("expect.toBeFocused", &["timeout"]),
    ("expect.toBeAttached", &["attached", "timeout"]),
    ("expect.toBeEditable", &["editable", "timeout"]),
    ("expect.toBeEmpty", &["timeout"]),
    ("expect.toBeInViewport", &["ratio", "timeout"]),
    ("expect.toHaveText", &["ignoreCase", "useInnerText", "timeout"]),
    (
        "expect.toContainText",
        &["ignoreCase", "useInnerText", "timeout"],
    ),
    ("expect.toHaveAttribute", &["ignoreCase", "timeout"]),
    ("expect.toHaveClass", &["timeout"]),
    ("expect.toContainClass", &["timeout"]),
    ("expect.toHaveCount", &["timeout"]),
    ("expect.toHaveValue", &["timeout"]),
    ("expect.toHaveValues", &["timeout"]),
    ("expect.toHaveId", &["timeout"]),
    ("expect.toHaveCSS", &["timeout"]),
    ("expect.toHaveAccessibleName", &["ignoreCase", "timeout"]),
    (
        "expect.toHaveAccessibleDescription",
        &["ignoreCase", "timeout"],
    ),
    (
        "expect.toHaveAccessibleErrorMessage",
        &["ignoreCase", "timeout"],
    ),
    ("expect.toHaveRole", &["timeout"]),
    ("expect.toHaveJSProperty", &["timeout"]),
    (
        "expect.toHaveScreenshot",
        &[
            "threshold",
            "maxDiffPixels",
            "maxDiffPixelRatio",
            "animations",
            "mask",
            "fullPage",
            "clip",
            "stylePath",
            "omitBackground",
            "maskColor",
            "caret",
            "scale",
            "timeout",
        ],
    ),
    ("expect.toMatchAriaSnapshot", &["name", "timeout"]),
    ("expect.toHaveURL", &["ignoreCase", "timeout"]),
    ("expect.toHaveTitle", &["timeout"]),
    ("expect.toPass", &["intervals", "timeout"]),
    ("expect.configure", &["timeout", "soft", "message"]),
    ("expect.poll", &["intervals", "message", "timeout"]),
];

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
        let Some(content) = read_bounded_utf8(&file.path) else {
            continue;
        };

        match file.kind {
            FileKind::Config => config_files.push(file.rel_path.clone()),
            FileKind::Spec => spec_files_count += 1,
            FileKind::Helper => helper_files_count += 1,
            FileKind::Workflow => workflow_files_count += 1,
            FileKind::PackageJson => {}
        }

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
                "On macOS, WebKit `https://` `fetch`/`XHR` routing falls back to the JS wrapper (`CONNECT` tunnels pass through transparently on macOS 14+); on Linux WebKit, HTTPS routing is intercepted natively.",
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

/// Reads a regular non-symlink UTF-8 file up to `MAX_FILE_BYTES`.
/// Symlinks, non-regular files, files exceeding `MAX_FILE_BYTES`, and non-UTF-8 files return `None`.
fn read_bounded_utf8(path: &Path) -> Option<String> {
    let lmeta = std::fs::symlink_metadata(path).ok()?;
    if lmeta.file_type().is_symlink() || !lmeta.file_type().is_file() {
        return None;
    }
    if lmeta.len() > MAX_FILE_BYTES {
        return None;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path).ok()?;
    let fmeta = file.metadata().ok()?;
    if !fmeta.is_file() || fmeta.len() > MAX_FILE_BYTES {
        return None;
    }
    let mut buf = Vec::with_capacity((fmeta.len() as usize).min(64 * 1024));
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > MAX_FILE_BYTES {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn collect_config_files(
    dir: &Path,
    depth: usize,
    max_files: usize,
    visited_files: &mut usize,
    out: &mut Vec<PathBuf>,
) {
    if depth > MAX_WALK_DEPTH || *visited_files >= max_files {
        return;
    }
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
        if *visited_files >= max_files {
            break;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_dir {
            if SKIPPED_DIRS.contains(&name) || depth >= MAX_WALK_DEPTH {
                continue;
            }
            collect_config_files(&path, depth + 1, max_files, visited_files, out);
        } else {
            *visited_files += 1;
            if is_playwright_config_filename(name) {
                out.push(path);
            }
        }
    }
}

fn discover_files(root: &Path) -> Vec<ScannedFile> {
    discover_files_with_cap(root, MAX_SCANNED_FILES)
}

fn discover_files_with_cap(root: &Path, max_files: usize) -> Vec<ScannedFile> {
    let mut config_paths = Vec::new();
    let mut config_visited = 0usize;
    collect_config_files(root, 0, max_files, &mut config_visited, &mut config_paths);
    let (mut spec_dirs, mut helper_dirs) = extract_configured_test_dirs(root, &config_paths);
    spec_dirs.sort();
    spec_dirs.dedup();
    helper_dirs.sort();
    helper_dirs.dedup();
    let restrict_to_test_dirs = !spec_dirs.is_empty();

    let mut out = Vec::new();
    let mut visited_files = 0usize;
    walk_dir(
        root,
        root,
        0,
        max_files,
        &mut visited_files,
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
        let Some(content) = read_bounded_utf8(cfg_path) else {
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
    depth: usize,
    max_files: usize,
    visited_files: &mut usize,
    spec_dirs: &[PathBuf],
    helper_dirs: &[PathBuf],
    restrict_to_test_dirs: bool,
    in_spec_dir: bool,
    in_helper_dir: bool,
    out: &mut Vec<ScannedFile>,
) {
    if depth > MAX_WALK_DEPTH || *visited_files >= max_files {
        return;
    }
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
        if *visited_files >= max_files {
            break;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_dir {
            if SKIPPED_DIRS.contains(&name) || depth >= MAX_WALK_DEPTH {
                continue;
            }
            let child_is_spec_dir = dir_allows_specs
                || (!restrict_to_test_dirs && DEFAULT_TEST_DIR_NAMES.contains(&name));
            let child_is_helper_dir = dir_allows_helpers
                || (!restrict_to_test_dirs && DEFAULT_TEST_DIR_NAMES.contains(&name));
            walk_dir(
                root,
                &path,
                depth + 1,
                max_files,
                visited_files,
                spec_dirs,
                helper_dirs,
                restrict_to_test_dirs,
                child_is_spec_dir,
                child_is_helper_dir,
                out,
            );
            continue;
        }

        // Count every visited non-directory file (matching or not) against `max_files`.
        *visited_files += 1;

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
        if contains_quoted(line, "@playwright/test")
            || contains_quoted(line, "@playwright/test/reporter")
            || contains_quoted(line, "playwright/test")
        {
            builder.record(
                "import_playwright_test",
                "@playwright/test imports",
                FindingCategory::Import,
                SupportStatus::Supported,
                "Drop-in supported — `playright test` executes `@playwright/test`, `playwright/test`, and `@playwright/test/reporter` imports directly without rewriting.",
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
                "`playwright` / `playwright-core` imports",
                FindingCategory::Import,
                SupportStatus::Supported,
                "Drop-in intercepted by `playright test` in both Bun and Node, and programmatic `chromium.launch()` / `webkit.launch()` / `request.newContext()` are backed by `playrightd`.",
                None,
                rel_path,
                line_no,
            );
        }

        // --- Engines ---
        if contains_quoted(line, "Desktop Firefox")
            || line.contains("browserName: 'firefox'")
            || line.contains("browserName: \"firefox\"")
            || line.contains("defaultBrowserType: 'firefox'")
            || line.contains("defaultBrowserType: \"firefox\"")
            || line.contains("firefox.launch")
            || (line.contains("import") && find_identifier(line, "firefox").is_some())
        {
            builder.record(
                "engine_firefox",
                "Firefox browser engine",
                FindingCategory::Engine,
                SupportStatus::Unsupported,
                "Firefox engine is not yet supported (`defaultBrowserType: 'firefox'` and `Desktop Firefox` reject with `UnsupportedByEngine`).",
                Some("#86"),
                rel_path,
                line_no,
            );
        }
        if contains_quoted(line, "Desktop Chrome")
            || contains_quoted(line, "Desktop Edge")
            || line.contains("browserName: 'chromium'")
            || line.contains("browserName: \"chromium\"")
            || line.contains("defaultBrowserType: 'chromium'")
            || line.contains("defaultBrowserType: \"chromium\"")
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
            || line.contains("defaultBrowserType: 'webkit'")
            || line.contains("defaultBrowserType: \"webkit\"")
            || line.contains("webkit.launch(")
            || (is_config && (line.contains("devices['iPhone") || line.contains("devices[\"iPhone") || line.contains("devices['iPad") || line.contains("devices[\"iPad")))
        {
            *uses_webkit = true;
            builder.record(
                "engine_webkit",
                "WebKit browser engine",
                FindingCategory::Engine,
                SupportStatus::Supported,
                "Supported natively on macOS (`WKWebView`) and on Linux via managed Playwright WPE WebKit (`playright install webkit`).",
                None,
                rel_path,
                line_no,
            );
        }

        // --- Programmatic Browser Launch & Backlog APIs ---
        if line.contains("chromium.launch(")
            || line.contains("webkit.launch(")
            || line.contains("browserType.launch(")
        {
            builder.record(
                "api_browser_launch",
                "Programmatic browserType.launch()",
                FindingCategory::Api,
                SupportStatus::Supported,
                "Programmatic `chromium.launch()` and `webkit.launch()` are supported standalone and in `globalSetup`, backed by PlayRight's shared `playrightd` daemon.",
                None,
                rel_path,
                line_no,
            );
        }
        if line.contains(".launchServer(") {
            builder.record(
                "api_launch_server",
                "browserType.launchServer()",
                FindingCategory::Api,
                SupportStatus::Supported,
                "Programmatic `chromium.launchServer()` and `webkit.launchServer()` are supported, backed by isolated authenticated `playrightd` TCP servers.",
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
                SupportStatus::Supported,
                "Remote `browserType.connect()` is supported against `launchServer()` `ws://` endpoints and `tcp://` `playrightd` listeners.",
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
                SupportStatus::Partial,
                "`connectOverCDP()` is Chromium-only (WebKit and Firefox reject with `UnsupportedByEngine`).",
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
                "`launchPersistentContext()` is Chromium-only (WebKit rejects with `UnsupportedByEngine` due to macOS `WKWebsiteDataStore` constraints).",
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
                SupportStatus::Supported,
                "Worker-scoped fixtures (`scope: 'worker'`) are supported and shared across tests within each worker.",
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
                SupportStatus::Supported,
                "`clock` applies to open pages, already-loaded same-origin/cross-origin iframes, and documents loaded after `install()`.",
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
                "Supported on Chromium (CDP), macOS 14+ WebKit (native per-context loopback proxy), and Linux WebKit (native protocol interception).",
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
            if find_identifier(line, "teardown").is_some() && line.contains(':') {
                builder.record(
                    "config_project_teardown",
                    "projects[].teardown",
                    FindingCategory::Config,
                    SupportStatus::Supported,
                    "Project `teardown` dependencies are supported (including setup failure, `--project`, `--shard`, and `--max-failures`).",
                    None,
                    rel_path,
                    line_no,
                );
            }
            if (find_identifier(line, "retries").is_some()
                || find_identifier(line, "timeout").is_some()
                || find_identifier(line, "testDir").is_some()
                || find_identifier(line, "outputDir").is_some())
                && line.contains(':')
            {
                builder.record(
                    "config_project_overrides",
                    "Per-project overrides (`retries`, `timeout`, `testDir`, `outputDir`)",
                    FindingCategory::Config,
                    SupportStatus::Supported,
                    "Top-level and per-project `retries`, `timeout`, `testDir`, and `outputDir` overrides are supported.",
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
                    "Single and array `globalSetup` / `globalTeardown` lifecycle hooks are supported.",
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

    let joined = lines.join("\n");
    if is_config {
        scan_webserver_wait_regex(rel_path, &joined, builder);
    } else {
        scan_unsupported_options(rel_path, &joined, builder);
    }
}

/// Flags `webServer.wait` with `stdout`/`stderr` regex matching in Playwright configs.
fn scan_webserver_wait_regex(rel_path: &str, src: &str, builder: &mut ReportBuilder) {
    if find_identifier(src, "webServer").is_none() {
        return;
    }
    let bytes = src.as_bytes();
    let mut offset = 0usize;
    while let Some(rel_pos) = find_identifier(&src[offset..], "wait") {
        let abs = offset + rel_pos;
        let after_key = abs + "wait".len();
        offset = after_key;
        let mut i = skip_ws(bytes, after_key);
        if i >= bytes.len() || bytes[i] != b':' {
            continue;
        }
        i = skip_ws(bytes, i + 1);
        if i >= bytes.len() || bytes[i] != b'{' {
            continue;
        }
        if let Some(close_brace) = find_matching_brace(src, i) {
            let block = &src[i + 1..close_brace];
            if find_identifier(block, "stdout").is_some()
                || find_identifier(block, "stderr").is_some()
            {
                let line_no = line_number_at(src, abs);
                builder.record(
                    "config_webserver_wait_regex",
                    "webServer.wait stdout/stderr regex matching",
                    FindingCategory::Config,
                    SupportStatus::Supported,
                    "`webServer.wait` (`stdout`/`stderr` regex readiness and named capture groups injected into `process.env`) is supported.",
                    None,
                    rel_path,
                    line_no,
                );
            }
        }
    }
}

fn line_number_at(src: &str, byte_offset: usize) -> usize {
    let clamped = byte_offset.min(src.len());
    src[..clamped].bytes().filter(|&b| b == b'\n').count() + 1
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// Skips a single/double/template string literal starting at `idx`, returning the index after closing quote.
fn skip_js_string(src: &str, idx: usize) -> usize {
    let bytes = src.as_bytes();
    if idx >= bytes.len() {
        return idx;
    }
    let q = bytes[idx];
    if q != b'\'' && q != b'"' && q != b'`' {
        return idx;
    }
    let mut i = idx + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == q {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn find_matching_delim(src: &str, open_idx: usize, open: u8, close: u8) -> Option<usize> {
    let bytes = src.as_bytes();
    if open_idx >= bytes.len() || bytes[open_idx] != open {
        return None;
    }
    let mut depth = 0usize;
    let mut i = open_idx;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' || b == b'"' || b == b'`' {
            i = skip_js_string(src, i);
            continue;
        }
        if b == open {
            depth += 1;
        } else if b == close {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn find_matching_brace(src: &str, open_idx: usize) -> Option<usize> {
    find_matching_delim(src, open_idx, b'{', b'}')
}

/// Returns the byte index immediately past a JS regex literal `/pattern/flags` starting at `start`
/// if `/` is in a regex-start position (after an operator, delimiter, or statement keyword) and
/// closes on the same line. Returns `None` for division operators or unterminated slashes.
fn skip_js_regex(src: &str, start: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    if start >= bytes.len() || bytes[start] != b'/' {
        return None;
    }
    if bytes.get(start + 1).is_some_and(|&n| n == b'/' || n == b'*') {
        return None;
    }
    // Check previous non-whitespace token to distinguish regex literal from division `/`.
    let mut prev = start;
    while prev > 0 && bytes[prev - 1].is_ascii_whitespace() {
        prev -= 1;
    }
    let can_start_regex = if prev == 0 {
        true
    } else {
        let pb = bytes[prev - 1];
        if matches!(
            pb,
            b'(' | b'[' | b'{' | b',' | b';' | b':' | b'=' | b'!' | b'&' | b'|' | b'?'
                | b'+' | b'-' | b'*' | b'%' | b'^' | b'~' | b'<' | b'>'
        ) {
            true
        } else if is_ident_char(pb as char) {
            let mut kw_start = prev - 1;
            while kw_start > 0 && is_ident_char(bytes[kw_start - 1] as char) {
                kw_start -= 1;
            }
            matches!(
                &src[kw_start..prev],
                "return"
                    | "case"
                    | "throw"
                    | "in"
                    | "of"
                    | "typeof"
                    | "void"
                    | "delete"
                    | "await"
                    | "yield"
                    | "new"
                    | "else"
                    | "do"
            )
        } else {
            false
        }
    };
    if !can_start_regex {
        return None;
    }

    let mut i = start + 1;
    let mut in_class = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' || b == b'\r' {
            return None;
        }
        if b == b'\\' {
            i += 2;
            continue;
        }
        if b == b'[' {
            in_class = true;
        } else if b == b']' && in_class {
            in_class = false;
        } else if b == b'/' && !in_class {
            i += 1;
            while i < bytes.len() && (bytes[i] as char).is_ascii_alphabetic() {
                i += 1;
            }
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Splits top-level call arguments inside `(...)` (exclusive of outer parens), returning `(start, end)` byte slices.
fn split_call_args(src: &str, open_paren: usize, close_paren: usize) -> Vec<(usize, usize)> {
    let bytes = src.as_bytes();
    let mut args = Vec::new();
    let mut start = open_paren + 1;
    let mut paren = 0usize;
    let mut brace = 0usize;
    let mut bracket = 0usize;
    let mut i = open_paren + 1;
    while i < close_paren {
        let b = bytes[i];
        if b == b'\'' || b == b'"' || b == b'`' {
            i = skip_js_string(src, i).min(close_paren);
            continue;
        }
        if b == b'/' {
            if let Some(end_re) = skip_js_regex(src, i) {
                i = end_re.min(close_paren);
                continue;
            }
        }
        match b {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b',' if paren == 0 && brace == 0 && bracket == 0 => {
                args.push((start, i));
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < close_paren && !src[start..close_paren].trim().is_empty() {
        args.push((start, close_paren));
    }
    args
}

/// Extracts top-level property keys `(key_name, byte_offset)` from an object literal `{ ... }`.
/// Ignores spread expressions (`...expr`) and nested object/array/call literals.
fn extract_object_literal_keys(src: &str, open_brace: usize, close_brace: usize) -> Vec<(String, usize)> {
    let bytes = src.as_bytes();
    let mut keys = Vec::new();
    let mut i = open_brace + 1;
    while i < close_brace {
        i = skip_ws(bytes, i);
        if i >= close_brace {
            break;
        }
        if bytes[i] == b',' {
            i += 1;
            continue;
        }
        // Skip spread entries (`...devices['Pixel 5']`) up to the next top-level comma.
        if bytes[i..close_brace].starts_with(b"...") {
            i = advance_to_next_top_level_comma(src, i + 3, close_brace);
            continue;
        }
        let key_start = i;
        let key_name = if bytes[i] == b'\'' || bytes[i] == b'"' {
            let q = bytes[i];
            let end_q = skip_js_string(src, i);
            if end_q <= i + 1 || bytes.get(end_q - 1) != Some(&q) {
                break;
            }
            let raw = &src[i + 1..end_q - 1];
            i = end_q;
            raw.to_string()
        } else if (bytes[i] as char).is_ascii_alphabetic() || bytes[i] == b'_' || bytes[i] == b'$' {
            let mut j = i + 1;
            while j < close_brace && is_ident_char(bytes[j] as char) {
                j += 1;
            }
            let raw = &src[i..j];
            i = j;
            raw.to_string()
        } else {
            // Computed key `[expr]: ...` or unexpected syntax — skip entry safely.
            i = advance_to_next_top_level_comma(src, i + 1, close_brace);
            continue;
        };

        i = skip_ws(bytes, i);
        if i < close_brace && bytes[i] == b':' {
            keys.push((key_name, key_start));
            i = advance_to_next_top_level_comma(src, i + 1, close_brace);
        } else if i >= close_brace || bytes[i] == b',' {
            // Shorthand property `{ force }`
            keys.push((key_name, key_start));
            if i < close_brace {
                i += 1;
            }
        } else {
            // Method shorthand or unknown syntax — skip entry.
            i = advance_to_next_top_level_comma(src, i, close_brace);
        }
    }
    keys
}

fn advance_to_next_top_level_comma(src: &str, mut i: usize, limit: usize) -> usize {
    let bytes = src.as_bytes();
    let mut paren = 0usize;
    let mut brace = 0usize;
    let mut bracket = 0usize;
    while i < limit {
        let b = bytes[i];
        if b == b'\'' || b == b'"' || b == b'`' {
            i = skip_js_string(src, i).min(limit);
            continue;
        }
        if b == b'/' {
            if let Some(end_re) = skip_js_regex(src, i) {
                i = end_re.min(limit);
                continue;
            }
        }
        match b {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b',' if paren == 0 && brace == 0 && bracket == 0 => {
                return i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    limit
}

fn supported_options_for(method: &str) -> Option<&'static [&'static str]> {
    SUPPORTED_METHOD_OPTIONS
        .iter()
        .find(|(m, _)| *m == method)
        .map(|(_, opts)| *opts)
}

fn is_page_like_receiver(receiver: &str) -> bool {
    if receiver == "page" || receiver == "popup" {
        return true;
    }
    let lower = receiver.to_ascii_lowercase();
    receiver.ends_with("Page")
        || lower.ends_with("_page")
        || (lower.starts_with("page")
            && receiver.len() > 4
            && receiver.as_bytes()[4].is_ascii_digit())
        || (lower.starts_with("popup")
            && (receiver.len() == 5
                || receiver.as_bytes()[5].is_ascii_digit()
                || receiver[5..].starts_with("Page")))
}

fn is_frame_like_receiver(receiver: &str) -> bool {
    if receiver == "frame" {
        return true;
    }
    let lower = receiver.to_ascii_lowercase();
    receiver.ends_with("Frame")
        || lower.ends_with("_frame")
        || (lower.starts_with("frame")
            && receiver.len() > 5
            && receiver.as_bytes()[5].is_ascii_digit())
}

fn is_locator_like_receiver(receiver: &str) -> bool {
    if receiver.is_empty() || receiver == "loc" || receiver == "locator" {
        return true;
    }
    let lower = receiver.to_ascii_lowercase();
    lower.contains("locator") || receiver.ends_with("Loc") || lower.ends_with("_loc")
}

/// Resolves `(canonical_method_name, min_options_arg_index)` for a `.method(` call site.
fn classify_method_call(receiver: &str, method: &str) -> Option<(&'static str, usize)> {
    let norm_receiver = if is_page_like_receiver(receiver) {
        "page"
    } else if is_frame_like_receiver(receiver) {
        "frame"
    } else {
        receiver
    };
    match (norm_receiver, method) {
        ("chromium" | "webkit" | "browserType", "launch") => Some(("browserType.launch", 0)),
        ("chromium" | "webkit" | "browserType", "launchPersistentContext") => {
            Some(("browserType.launchPersistentContext", 1))
        }
        ("chromium" | "webkit" | "browserType", "launchServer") => {
            Some(("browserType.launchServer", 0))
        }
        ("chromium" | "webkit" | "browserType", "connect") => Some(("browserType.connect", 1)),
        ("chromium" | "webkit" | "browserType", "connectOverCDP") => {
            Some(("browserType.connectOverCDP", 1))
        }
        ("request", "newContext") => Some(("request.newContext", 0)),
        ("clock", "install") => Some(("clock.install", 0)),
        ("browser", "newContext") => Some(("browser.newContext", 0)),
        ("context", "clearCookies") => Some(("context.clearCookies", 0)),
        ("context", "grantPermissions") => Some(("context.grantPermissions", 1)),
        ("context", "route") => Some(("context.route", 2)),
        ("context", "routeFromHAR") => Some(("context.routeFromHAR", 1)),
        ("context", "storageState") => Some(("context.storageState", 0)),
        ("page", "route") => Some(("page.route", 2)),
        ("page", "routeFromHAR") => Some(("page.routeFromHAR", 1)),
        ("page", "goto") => Some(("page.goto", 1)),
        ("page", "reload") => Some(("page.reload", 0)),
        ("page", "goBack") => Some(("page.goBack", 0)),
        ("page", "goForward") => Some(("page.goForward", 0)),
        ("page", "setContent") => Some(("page.setContent", 1)),
        ("page", "emulateMedia") => Some(("page.emulateMedia", 0)),
        ("page", "waitForURL") => Some(("page.waitForURL", 1)),
        ("page", "waitForSelector") => Some(("page.waitForSelector", 1)),
        ("page", "waitForRequest") => Some(("page.waitForRequest", 1)),
        ("page", "waitForResponse") => Some(("page.waitForResponse", 1)),
        ("page", "screenshot") => Some(("page.screenshot", 0)),
        ("frame", "goto") => Some(("frame.goto", 1)),
        ("frame", "waitForSelector") => Some(("frame.waitForSelector", 1)),
        ("route", "fulfill") => Some(("route.fulfill", 0)),
        ("route", "continue") => Some(("route.continue", 0)),
        ("route", "fallback") => Some(("route.fallback", 0)),
        ("route", "fetch") => Some(("route.fetch", 0)),
        ("expect", "configure") => Some(("expect.configure", 0)),
        ("expect", "poll") => Some(("expect.poll", 1)),
        // `page.*` / `frame.*` selector-first shorthands shift the options arg index by +1
        // so data arguments (`values`, `files`, `eventInit`) are never misclassified as options.
        ("page" | "frame", "click") => Some(("locator.click", 1)),
        ("page" | "frame", "dblclick") => Some(("locator.dblclick", 1)),
        ("page" | "frame", "hover") => Some(("locator.hover", 1)),
        ("page" | "frame", "tap") => Some(("locator.tap", 1)),
        ("page" | "frame", "check") => Some(("locator.check", 1)),
        ("page" | "frame", "uncheck") => Some(("locator.uncheck", 1)),
        ("page" | "frame", "setChecked") => Some(("locator.setChecked", 2)),
        ("page" | "frame", "fill") => Some(("locator.fill", 2)),
        ("page" | "frame", "press") => Some(("locator.press", 2)),
        ("page" | "frame", "type") => Some(("locator.type", 2)),
        ("page" | "frame", "selectOption") => Some(("locator.selectOption", 2)),
        ("page" | "frame", "setInputFiles") => Some(("locator.setInputFiles", 2)),
        ("page" | "frame", "focus") => Some(("locator.focus", 1)),
        ("page" | "frame", "dispatchEvent") => Some(("locator.dispatchEvent", 3)),
        (_, "filter") => Some(("locator.filter", 0)),
        (_, "getByRole") => Some(("locator.getByRole", 1)),
        (_, "getByText") => Some(("locator.getByText", 1)),
        (_, "getByLabel") => Some(("locator.getByLabel", 1)),
        (_, "getByPlaceholder") => Some(("locator.getByPlaceholder", 1)),
        (_, "getByAltText") => Some(("locator.getByAltText", 1)),
        (_, "getByTitle") => Some(("locator.getByTitle", 1)),
        (_, "click") => Some(("locator.click", 0)),
        (_, "dblclick") => Some(("locator.dblclick", 0)),
        (_, "hover") => Some(("locator.hover", 0)),
        (_, "tap") => Some(("locator.tap", 0)),
        (_, "check") => Some(("locator.check", 0)),
        (_, "uncheck") => Some(("locator.uncheck", 0)),
        (_, "setChecked") => Some(("locator.setChecked", 1)),
        (_, "fill") => Some(("locator.fill", 1)),
        (_, "clear") => Some(("locator.clear", 0)),
        (_, "press") => Some(("locator.press", 1)),
        (_, "pressSequentially") => Some(("locator.pressSequentially", 1)),
        (_, "type") => Some(("locator.type", 1)),
        (_, "selectOption") => Some(("locator.selectOption", 1)),
        (_, "setInputFiles") => Some(("locator.setInputFiles", 1)),
        (_, "focus") => Some(("locator.focus", 0)),
        (_, "blur") => Some(("locator.blur", 0)),
        (_, "selectText") => Some(("locator.selectText", 0)),
        (_, "scrollIntoViewIfNeeded") => Some(("locator.scrollIntoViewIfNeeded", 0)),
        (_, "dispatchEvent") => Some(("locator.dispatchEvent", 2)),
        (_, "waitFor") => Some(("locator.waitFor", 0)),
        (_, "screenshot") => Some(("locator.screenshot", 0)),
        (_, "dragTo") => Some(("locator.dragTo", 1)),
        (_, "toBeVisible") => Some(("expect.toBeVisible", 0)),
        (_, "toBeHidden") => Some(("expect.toBeHidden", 0)),
        (_, "toBeEnabled") => Some(("expect.toBeEnabled", 0)),
        (_, "toBeDisabled") => Some(("expect.toBeDisabled", 0)),
        (_, "toBeChecked") => Some(("expect.toBeChecked", 0)),
        (_, "toBeFocused") => Some(("expect.toBeFocused", 0)),
        (_, "toBeAttached") => Some(("expect.toBeAttached", 0)),
        (_, "toBeEditable") => Some(("expect.toBeEditable", 0)),
        (_, "toBeEmpty") => Some(("expect.toBeEmpty", 0)),
        (_, "toBeInViewport") => Some(("expect.toBeInViewport", 0)),
        (_, "toHaveText") => Some(("expect.toHaveText", 1)),
        (_, "toContainText") => Some(("expect.toContainText", 1)),
        (_, "toHaveAttribute") => Some(("expect.toHaveAttribute", 2)),
        (_, "toHaveClass") => Some(("expect.toHaveClass", 1)),
        (_, "toContainClass") => Some(("expect.toContainClass", 1)),
        (_, "toHaveCount") => Some(("expect.toHaveCount", 1)),
        (_, "toHaveValue") => Some(("expect.toHaveValue", 1)),
        (_, "toHaveValues") => Some(("expect.toHaveValues", 1)),
        (_, "toHaveId") => Some(("expect.toHaveId", 1)),
        (_, "toHaveCSS") => Some(("expect.toHaveCSS", 2)),
        (_, "toHaveAccessibleName") => Some(("expect.toHaveAccessibleName", 1)),
        (_, "toHaveAccessibleDescription") => Some(("expect.toHaveAccessibleDescription", 1)),
        (_, "toHaveAccessibleErrorMessage") => Some(("expect.toHaveAccessibleErrorMessage", 1)),
        (_, "toHaveRole") => Some(("expect.toHaveRole", 1)),
        (_, "toHaveJSProperty") => Some(("expect.toHaveJSProperty", 2)),
        (_, "toHaveScreenshot") => Some(("expect.toHaveScreenshot", 0)),
        (_, "toMatchAriaSnapshot") => Some(("expect.toMatchAriaSnapshot", 0)),
        (_, "toHaveURL") => Some(("expect.toHaveURL", 1)),
        (_, "toHaveTitle") => Some(("expect.toHaveTitle", 1)),
        (_, "toPass") => Some(("expect.toPass", 0)),
        _ => None,
    }
}

/// Precomputes matching delimiter offsets `(open_to_close, close_to_open)` for `(`, `{`, `[`
/// in a single O(N) pass, preventing quadratic rescans on deeply nested calls in large files.
fn build_delimiter_match_table(src: &str) -> (BTreeMap<usize, usize>, BTreeMap<usize, usize>) {
    let bytes = src.as_bytes();
    let mut open_to_close = BTreeMap::new();
    let mut close_to_open = BTreeMap::new();
    let mut stack: Vec<(u8, usize)> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' || b == b'"' || b == b'`' {
            i = skip_js_string(src, i);
            continue;
        }
        if b == b'/' {
            if let Some(end_re) = skip_js_regex(src, i) {
                i = end_re;
                continue;
            }
        }
        match b {
            b'(' | b'{' | b'[' => stack.push((b, i)),
            b')' | b'}' | b']' => {
                let expected = match b {
                    b')' => b'(',
                    b'}' => b'{',
                    _ => b'[',
                };
                if let Some(&(open, open_idx)) = stack.last() {
                    if open == expected {
                        stack.pop();
                        open_to_close.insert(open_idx, i);
                        close_to_open.insert(i, open_idx);
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    (open_to_close, close_to_open)
}

/// Scans comment-stripped spec/helper source for Playwright method calls passing option keys
/// that are not in `SUPPORTED_METHOD_OPTIONS` (mirrored from `packages/test/src/optionGuard.ts`).
fn scan_unsupported_options(rel_path: &str, src: &str, builder: &mut ReportBuilder) {
    let bytes = src.as_bytes();
    let (delim_matches, close_to_open) = build_delimiter_match_table(src);
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' || b == b'"' || b == b'`' {
            i = skip_js_string(src, i);
            continue;
        }
        if b == b'/' {
            if let Some(end_re) = skip_js_regex(src, i) {
                i = end_re;
                continue;
            }
        }
        if b != b'.' {
            i += 1;
            continue;
        }
        // Extract receiver identifier immediately preceding `.` (if any)
        let mut recv_end = i;
        while recv_end > 0 && bytes[recv_end - 1].is_ascii_whitespace() {
            recv_end -= 1;
        }
        let mut recv_start = recv_end;
        while recv_start > 0 && is_ident_char(bytes[recv_start - 1] as char) {
            recv_start -= 1;
        }
        let mut receiver = &src[recv_start..recv_end];
        // Recognize chained frame calls like `page.mainFrame().dispatchEvent(...)` or
        // `el.contentFrame().selectOption(...)` as `frame` receivers.
        if receiver.is_empty() && recv_end > 0 && bytes[recv_end - 1] == b')' {
            if let Some(&open_idx) = close_to_open.get(&(recv_end - 1)) {
                let mut fn_end = open_idx;
                while fn_end > 0 && bytes[fn_end - 1].is_ascii_whitespace() {
                    fn_end -= 1;
                }
                let mut fn_start = fn_end;
                while fn_start > 0 && is_ident_char(bytes[fn_start - 1] as char) {
                    fn_start -= 1;
                }
                if matches!(
                    &src[fn_start..fn_end],
                    "mainFrame" | "contentFrame" | "frame" | "parentFrame"
                ) {
                    receiver = "frame";
                }
            }
        }

        // Extract method name following `.`
        let method_start = skip_ws(bytes, i + 1);
        let mut method_end = method_start;
        while method_end < bytes.len() && is_ident_char(bytes[method_end] as char) {
            method_end += 1;
        }
        if method_end == method_start {
            i += 1;
            continue;
        }
        let method_name = &src[method_start..method_end];
        let after_method = skip_ws(bytes, method_end);
        if after_method >= bytes.len() || bytes[after_method] != b'(' {
            i = method_end;
            continue;
        }
        let Some((canonical_method, min_arg_idx)) = classify_method_call(receiver, method_name)
        else {
            i = method_end;
            continue;
        };
        let Some(allowed) = supported_options_for(canonical_method) else {
            i = method_end;
            continue;
        };
        let Some(&close_paren) = delim_matches.get(&after_method) else {
            i = after_method + 1;
            continue;
        };

        let args = split_call_args(src, after_method, close_paren);
        let is_connect_overload_method = matches!(
            canonical_method,
            "browserType.connect" | "browserType.connectOverCDP"
        );
        let is_object_literal_arg = |arg_start: usize, arg_end: usize| -> bool {
            let ts = skip_ws(bytes, arg_start);
            let mut te = arg_end;
            while te > ts && bytes[te - 1].is_ascii_whitespace() {
                te -= 1;
            }
            ts < te
                && bytes[ts] == b'{'
                && bytes[te - 1] == b'}'
                && delim_matches.get(&ts).copied() == Some(te - 1)
        };
        let (opt_arg, is_single_obj_connect) = if is_connect_overload_method {
            if args
                .first()
                .is_some_and(|&(s, e)| is_object_literal_arg(s, e))
            {
                (args.first().copied(), true)
            } else {
                (args.get(1).copied(), false)
            }
        } else if args.len() > min_arg_idx {
            (args.last().copied(), false)
        } else {
            (None, false)
        };
        if let Some((last_start, last_end)) = opt_arg {
            let trimmed_start = skip_ws(bytes, last_start);
            let mut trimmed_end = last_end;
            while trimmed_end > trimmed_start && bytes[trimmed_end - 1].is_ascii_whitespace() {
                trimmed_end -= 1;
            }
            if trimmed_start < trimmed_end
                && bytes[trimmed_start] == b'{'
                && bytes[trimmed_end - 1] == b'}'
                && delim_matches.get(&trimmed_start).copied() == Some(trimmed_end - 1)
            {
                let keys = extract_object_literal_keys(src, trimmed_start, trimmed_end - 1);
                // Avoid false positives on non-Playwright `.filter({...})` calls (e.g., `store.filter({ status: 'active' })`)
                // unless the receiver is chained/locator-like OR at least one Playwright filter option key is present.
                let skip_non_playwright_filter = canonical_method == "locator.filter"
                    && !is_locator_like_receiver(receiver)
                    && !keys.iter().any(|(k, _)| allowed.contains(&k.as_str()));
                // On unknown receivers (e.g., `tab.selectOption('#s', { label: 'US' })` or
                // `tab.setInputFiles('#u', { name, mimeType, buffer })`), do not misclassify
                // Playwright data-object arguments as unsupported options.
                let is_known_data_arg_on_unknown_receiver = !is_page_like_receiver(receiver)
                    && !is_frame_like_receiver(receiver)
                    && args.len() == 2
                    && !keys.is_empty()
                    && match canonical_method {
                        "locator.selectOption" => keys
                            .iter()
                            .all(|(k, _)| matches!(k.as_str(), "value" | "label" | "index")),
                        "locator.setInputFiles" => keys
                            .iter()
                            .all(|(k, _)| matches!(k.as_str(), "name" | "mimeType" | "buffer")),
                        _ => false,
                    };
                if !skip_non_playwright_filter && !is_known_data_arg_on_unknown_receiver {
                    for (key, key_offset) in keys {
                        if is_single_obj_connect && key == "wsEndpoint" {
                            continue;
                        }
                        if !allowed.contains(&key.as_str()) {
                            let line_no = line_number_at(src, key_offset);
                            let method_slug = canonical_method.replace('.', "_");
                            let id = format!("unsupported_option_{method_slug}_{key}");
                            let feature =
                                format!("Unsupported option `{key}` in `{canonical_method}()`");
                            let msg = format!(
                                "Option `{key}` is not supported by `{canonical_method}()` (supported: {}).",
                                allowed.join(", ")
                            );
                            builder.record(
                                &id,
                                &feature,
                                FindingCategory::Api,
                                SupportStatus::Unsupported,
                                &msg,
                                None,
                                rel_path,
                                line_no,
                            );
                        }
                    }
                }
            }
        }

        i = after_method + 1;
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
        assert!(report.findings.iter().any(|f| f.id == "fixture_worker_scope" && f.status == SupportStatus::Supported));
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

    #[test]
    fn supported_method_options_stays_in_sync_with_option_guard_ts() {
        let guard_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../packages/test/src/optionGuard.ts");
        let src = std::fs::read_to_string(&guard_path).expect("read optionGuard.ts");
        let start = src
            .find("export const SUPPORTED_OPTIONS")
            .expect("SUPPORTED_OPTIONS");
        let block = &src[start..];
        let end = block.find("} as const").expect("end of SUPPORTED_OPTIONS");
        let body = &block[..end];

        let mut guard_map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut cur_method: Option<String> = None;
        for line in body.lines() {
            let trimmed = line.trim();
            if let Some((left, right)) = trimmed.split_once(':') {
                let key = left.trim().trim_matches('\'').trim_matches('"');
                if key.contains('.') && right.contains('[') {
                    let entry = guard_map.entry(key.to_string()).or_default();
                    for part in right.split('\'').skip(1).step_by(2) {
                        if !part.is_empty() {
                            entry.insert(part.to_string());
                        }
                    }
                    cur_method = if right.contains(']') {
                        None
                    } else {
                        Some(key.to_string())
                    };
                    continue;
                }
            }
            if let Some(ref m) = cur_method {
                let entry = guard_map.entry(m.clone()).or_default();
                for part in trimmed.split('\'').skip(1).step_by(2) {
                    if !part.is_empty() {
                        entry.insert(part.to_string());
                    }
                }
                if trimmed.contains(']') {
                    cur_method = None;
                }
            }
        }

        // Every method and option key in optionGuard.ts MUST be present in SUPPORTED_METHOD_OPTIONS.
        for (method, keys) in &guard_map {
            let allowed = supported_options_for(method)
                .unwrap_or_else(|| panic!("missing method {method} in SUPPORTED_METHOD_OPTIONS"));
            for k in keys {
                assert!(
                    allowed.contains(&k.as_str()),
                    "missing option `{k}` for `{method}` in migrate_report::SUPPORTED_METHOD_OPTIONS"
                );
            }
        }
        // Reverse check: no stale extra keys in SUPPORTED_METHOD_OPTIONS (except `defaultBrowserType`
        // added in parallel Track 2 SDK commit before branch merge).
        for (method, allowed) in SUPPORTED_METHOD_OPTIONS {
            let guard_keys = guard_map
                .get(*method)
                .unwrap_or_else(|| panic!("extra method {method} not in optionGuard.ts"));
            for k in *allowed {
                if *method == "browser.newContext" && *k == "defaultBrowserType" {
                    continue;
                }
                assert!(
                    guard_keys.contains(*k),
                    "stale option `{k}` for `{method}` in migrate_report::SUPPORTED_METHOD_OPTIONS not present in optionGuard.ts"
                );
            }
        }
    }

    #[test]
    fn walk_dir_caps_total_visited_files_including_non_matching_assets() {
        let dir = TempDir::new("visited-cap");
        // Write 12 non-matching asset files sorted before `tests/z.spec.ts`.
        for i in 0..12 {
            dir.write(&format!("assets/img_{i:02}.png"), "fake-png");
        }
        dir.write(
            "tests/z.spec.ts",
            "import { test } from '@playwright/test';\ntest('x', async () => {});\n",
        );

        let capped = discover_files_with_cap(&dir.0, 5);
        assert!(
            capped.is_empty(),
            "visited-file cap must stop traversal after 5 non-matching files, got {} scanned",
            capped.len()
        );

        let uncapped = discover_files_with_cap(&dir.0, 100);
        assert_eq!(uncapped.len(), 1);
        assert_eq!(uncapped[0].rel_path, "tests/z.spec.ts");
    }

    #[test]
    fn unsupported_options_handles_page_frame_aliases_unknown_data_args_and_regex_literals() {
        let src = r#"
import { test, expect } from '@playwright/test';
test('aliases and regexes', async ({ page }) => {
  const popup = await page.waitForEvent('popup');
  const adminPage = page;
  const childFrame = page.mainFrame();
  await popup.selectOption('#country', { label: 'US' });
  await popup.setInputFiles('#up', { name: 'a.txt', mimeType: 'text/plain', buffer: Buffer.from('hi') });
  await adminPage.selectOption('#s', { value: '1' });
  await childFrame.setInputFiles('#f', { name: 'b.txt', mimeType: 'text/plain', buffer: Buffer.from('x') });
  await customTab.selectOption('#s', { label: 'FR' });
  await customTab.setInputFiles('#u', { name: 'c.txt', mimeType: 'text/plain', buffer: Buffer.from('y') });
  const active = store.filter({ status: 'active' });
  await expect(page).toHaveURL(/\/api\(/, { timeout: 5000 });
  await expect(page).toHaveURL(/\/api\(/, { bogusUrlOpt: true });
  await page.locator('div').filter({ bogusFilterOpt: true }).click();
});
"#;
        let mut builder = ReportBuilder::new();
        scan_unsupported_options("tests/m2.spec.ts", src, &mut builder);
        let ids: Vec<String> = builder.findings.keys().cloned().collect();
        assert!(
            ids.contains(&"unsupported_option_expect_toHaveURL_bogusUrlOpt".to_string()),
            "expected bogusUrlOpt after regex with unbalanced paren, got {ids:?}"
        );
        assert!(
            ids.contains(&"unsupported_option_locator_filter_bogusFilterOpt".to_string()),
            "expected bogusFilterOpt on chained locator.filter, got {ids:?}"
        );
        assert_eq!(
            ids.len(),
            2,
            "unexpected false-positive unsupported options: {ids:?}"
        );
    }

    #[test]
    fn wave3_remote_and_persistent_findings_report_supported_and_partial() {
        let dir = TempDir::new("wave3-findings");
        dir.write(
            "playwright.config.ts",
            "import { defineConfig } from '@playwright/test';\nexport default defineConfig({ testDir: './tests' });\n",
        );
        dir.write(
            "tests/remote.spec.ts",
            r#"import { test } from '@playwright/test';
import { chromium } from 'playwright';

test('wave3 APIs', async () => {
  const srv = await chromium.launchServer({ host: '127.0.0.1', port: 0, wsPath: '/secret' });
  const b = await chromium.connect(srv.wsEndpoint(), { timeout: 5000 });
  const cdp = await chromium.connectOverCDP('http://127.0.0.1:9222', { timeout: 5000 });
  const ctx = await chromium.launchPersistentContext('/tmp/profile', { viewport: null });
  await ctx.close();
  await cdp.close();
  await b.close();
  await srv.close();
});
"#,
        );
        let report = analyze_directory(&dir.0).expect("analyze");
        assert!(report
            .findings
            .iter()
            .any(|f| f.id == "api_launch_server" && f.status == SupportStatus::Supported));
        assert!(report
            .findings
            .iter()
            .any(|f| f.id == "api_browser_connect" && f.status == SupportStatus::Supported));
        assert!(report
            .findings
            .iter()
            .any(|f| f.id == "api_connect_over_cdp" && f.status == SupportStatus::Partial));
        assert!(report
            .findings
            .iter()
            .any(|f| f.id == "api_persistent_context" && f.status == SupportStatus::Partial));
        assert_eq!(report.summary.unsupported_count, 0);
    }

    #[test]
    fn connect_and_connect_over_cdp_lint_both_one_arg_and_two_arg_overloads() {
        let src = r#"
import { chromium } from '@playwright/test';
async function run() {
  await chromium.connect({ wsEndpoint: 'ws://127.0.0.1:9444/tok', timeout: 5000 });
  await chromium.connect({ wsEndpoint: 'ws://127.0.0.1:9444/tok', exposeNetwork: '*' });
  await chromium.connect('ws://127.0.0.1:9444/tok', { bogusTwoArgConnect: true });
  await chromium.connectOverCDP({ endpointURL: 'http://127.0.0.1:9222', timeout: 5000 });
  await chromium.connectOverCDP({ endpointURL: 'http://127.0.0.1:9222', bogusOneArgCdp: true });
  await chromium.connectOverCDP('http://127.0.0.1:9222', { bogusTwoArgCdp: true });
}
"#;
        let mut builder = ReportBuilder::new();
        scan_unsupported_options("tests/connect.spec.ts", src, &mut builder);
        let ids: Vec<String> = builder.findings.keys().cloned().collect();
        assert!(
            ids.contains(&"unsupported_option_browserType_connect_exposeNetwork".to_string()),
            "missing 1-arg connect unsupported option: {ids:?}"
        );
        assert!(
            ids.contains(&"unsupported_option_browserType_connect_bogusTwoArgConnect".to_string()),
            "missing 2-arg connect unsupported option: {ids:?}"
        );
        assert!(
            ids.contains(&"unsupported_option_browserType_connectOverCDP_bogusOneArgCdp".to_string()),
            "missing 1-arg connectOverCDP unsupported option: {ids:?}"
        );
        assert!(
            ids.contains(&"unsupported_option_browserType_connectOverCDP_bogusTwoArgCdp".to_string()),
            "missing 2-arg connectOverCDP unsupported option: {ids:?}"
        );
        assert_eq!(
            ids.len(),
            4,
            "unexpected extra unsupported option findings (wsEndpoint/endpointURL/timeout should be accepted): {ids:?}"
        );
    }
}
