//! Interactive Visual Review UI (`playright review`) and visual diff manifest (#136).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Semaphore};

use crate::test_runner::{MatrixCellMeta, TestResultEvent};

pub(crate) const VISUAL_MANIFEST_FILENAME: &str = ".playright-visual.json";
pub(crate) const DEFAULT_VISUAL_MANIFEST: &str = "test-results/.playright-visual.json";
pub(crate) const VISUAL_BACKUP_DIRNAME: &str = ".playright-visual-backups";
pub(crate) const VISUAL_MANIFEST_VERSION: u32 = 1;
pub(crate) const DEFAULT_REVIEW_HOST: &str = "127.0.0.1";
pub(crate) const DEFAULT_REVIEW_PORT: u16 = 9324;

const REVIEW_CONN_LIMIT: usize = 64;
const MAX_REVIEW_HEADER_BYTES: usize = 32 * 1024;
const MAX_REVIEW_BODY_BYTES: usize = 64 * 1024;
const REVIEW_REQUEST_TIMEOUT_SECS: u64 = 15;
const REVIEW_CSP: &str = "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'";

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct ReviewCmdOpts {
    pub path: Option<PathBuf>,
    pub host: String,
    pub port: u16,
    pub no_open: bool,
    pub json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum VisualReviewStatus {
    #[default]
    Pending,
    Accepted,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualMatrixCell {
    pub id: String,
    pub viewport: String,
    pub width: u32,
    pub height: u32,
    pub theme: String,
    pub engine: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_project: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualMatrixSummary {
    #[serde(default)]
    pub viewports: Vec<String>,
    #[serde(default)]
    pub themes: Vec<String>,
    #[serde(default)]
    pub engines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualMatrixGroup {
    pub group_key: String,
    pub test_title: String,
    pub file: String,
    pub line: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_project: Option<String>,
    pub item_ids: Vec<String>,
    pub pending: usize,
    pub accepted: usize,
    pub rejected: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VisualDiffItem {
    pub id: String,
    pub test_title: String,
    pub file: String,
    pub line: u32,
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub expected_path: String,
    pub actual_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_path: Option<String>,
    pub is_new_baseline: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_size: Option<(u32, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_size: Option<(u32, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_pixels: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_ratio: Option<f64>,
    #[serde(default)]
    pub status: VisualReviewStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub backup_was_missing: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matrix: Option<VisualMatrixCell>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_name: Option<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn default_manifest_version() -> u32 {
    VISUAL_MANIFEST_VERSION
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VisualReviewManifest {
    #[serde(default = "default_manifest_version")]
    pub version: u32,
    pub generated_at_ms: u64,
    pub workspace_root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matrix: Option<VisualMatrixSummary>,
    #[serde(default)]
    pub items: Vec<VisualDiffItem>,
}

#[derive(Debug, Deserialize)]
struct ItemIdRequest {
    id: String,
}

#[derive(Debug, Default, Deserialize)]
struct AcceptAllRequest {
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    viewport: Option<String>,
    #[serde(default)]
    theme: Option<String>,
    #[serde(default)]
    engine: Option<String>,
    #[serde(default)]
    ids: Option<Vec<String>>,
}

struct ReviewState {
    manifest: VisualReviewManifest,
}

struct ReviewServerCtx {
    workspace_canon: PathBuf,
    results_dir_canon: PathBuf,
    manifest_path: PathBuf,
    bound_host: String,
    bound_port: u16,
    state: Mutex<ReviewState>,
}

enum ReadReqOutcome {
    Eof,
    BadRequest(&'static str),
    PayloadTooLarge,
    Request {
        method: String,
        target: String,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    },
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Deterministic 16-hex-char SHA-256 ID for a visual diff item.
pub(crate) fn compute_item_id(
    file: &str,
    test_title: &str,
    project: &str,
    expected_path: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(file.as_bytes());
    hasher.update(b"\0");
    hasher.update(test_title.as_bytes());
    hasher.update(b"\0");
    hasher.update(project.as_bytes());
    hasher.update(b"\0");
    hasher.update(expected_path.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PathValidationError {
    NotFound(String),
    Forbidden(String),
}

impl std::fmt::Display for PathValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(m) | Self::Forbidden(m) => f.write_str(m),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct ImageMetrics {
    pub(crate) expected_size: Option<(u32, u32)>,
    pub(crate) actual_size: Option<(u32, u32)>,
    pub(crate) diff_pixels: Option<u64>,
    pub(crate) diff_ratio: Option<f64>,
}

/// Computes image dimensions and pixel diff metrics using the `image` crate.
pub(crate) fn compute_image_metrics(expected_path: &Path, actual_path: &Path) -> ImageMetrics {
    let exp_img = if expected_path.is_file() {
        image::open(expected_path)
            .ok()
            .map(image::DynamicImage::into_rgba8)
    } else {
        None
    };
    let act_img = if actual_path.is_file() {
        image::open(actual_path)
            .ok()
            .map(image::DynamicImage::into_rgba8)
    } else {
        None
    };

    let expected_size = exp_img.as_ref().map(image::RgbaImage::dimensions);
    let actual_size = act_img.as_ref().map(image::RgbaImage::dimensions);

    let (diff_pixels, diff_ratio) = match (exp_img, act_img) {
        (Some(exp), Some(act)) => {
            let (ew, eh) = exp.dimensions();
            let (aw, ah) = act.dimensions();
            let max_w = ew.max(aw);
            let max_h = eh.max(ah);
            let total = u64::from(max_w) * u64::from(max_h);
            if total == 0 {
                (Some(0), Some(0.0))
            } else {
                let mut diff: u64 = 0;
                for y in 0..max_h {
                    for x in 0..max_w {
                        if x < ew && y < eh && x < aw && y < ah {
                            if exp.get_pixel(x, y).0 != act.get_pixel(x, y).0 {
                                diff += 1;
                            }
                        } else {
                            diff += 1;
                        }
                    }
                }
                let ratio = diff as f64 / total as f64;
                (Some(diff), Some((ratio * 10_000.0).round() / 10_000.0))
            }
        }
        _ => (None, None),
    };

    ImageMetrics {
        expected_size,
        actual_size,
        diff_pixels,
        diff_ratio,
    }
}

fn sanitize_snapshot_prefix(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Derives a logical snapshot name by stripping the file extension and any leading/trailing
/// `<project>-` or `<cell_id>-` matrix prefix/suffix so cross-matrix variants group together.
pub(crate) fn derive_snapshot_name(
    expected_path: &str,
    project: &str,
    cell_id: Option<&str>,
) -> Option<String> {
    let stem = Path::new(expected_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;

    let sanitized_project = sanitize_snapshot_prefix(project);
    let mut prefixes: Vec<String> = Vec::new();
    if !project.is_empty() {
        prefixes.push(format!("{project}-"));
        if sanitized_project != project && !sanitized_project.is_empty() {
            prefixes.push(format!("{sanitized_project}-"));
        }
    }
    if let Some(cid) = cell_id.filter(|s| !s.is_empty()) {
        let p = format!("{cid}-");
        if !prefixes.contains(&p) {
            prefixes.push(p);
        }
    }
    for prefix in &prefixes {
        if let Some(rest) = stem
            .strip_prefix(prefix.as_str())
            .filter(|r| !r.is_empty())
        {
            return Some(rest.to_string());
        }
    }

    let mut suffixes: Vec<String> = Vec::new();
    if !project.is_empty() {
        suffixes.push(format!("-{project}"));
        if sanitized_project != project && !sanitized_project.is_empty() {
            suffixes.push(format!("-{sanitized_project}"));
        }
    }
    if let Some(cid) = cell_id.filter(|s| !s.is_empty()) {
        let s = format!("-{cid}");
        if !suffixes.contains(&s) {
            suffixes.push(s);
        }
    }
    for suffix in &suffixes {
        if let Some(rest) = stem
            .strip_suffix(suffix.as_str())
            .filter(|r| !r.is_empty())
        {
            return Some(rest.to_string());
        }
    }

    Some(stem.to_string())
}

fn push_unique(list: &mut Vec<String>, seen: &mut HashSet<String>, value: &str) {
    let trimmed = value.trim();
    if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
        list.push(trimmed.to_string());
    }
}

pub(crate) fn summarize_matrix_from_items(items: &[VisualDiffItem]) -> Option<VisualMatrixSummary> {
    let mut viewports = Vec::new();
    let mut themes = Vec::new();
    let mut engines = Vec::new();
    let mut seen_vp = HashSet::new();
    let mut seen_th = HashSet::new();
    let mut seen_en = HashSet::new();
    let mut any = false;

    for item in items {
        let Some(ref cell) = item.matrix else {
            continue;
        };
        any = true;
        push_unique(&mut viewports, &mut seen_vp, &cell.viewport);
        push_unique(&mut themes, &mut seen_th, &cell.theme);
        push_unique(&mut engines, &mut seen_en, &cell.engine);
    }

    if any {
        Some(VisualMatrixSummary {
            viewports,
            themes,
            engines,
        })
    } else {
        None
    }
}

fn compute_group_key(
    file: &str,
    test_title: &str,
    snapshot_name: &str,
    base_project: Option<&str>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(file.as_bytes());
    hasher.update(b"\0");
    hasher.update(test_title.as_bytes());
    hasher.update(b"\0");
    hasher.update(snapshot_name.as_bytes());
    hasher.update(b"\0");
    if let Some(bp) = base_project {
        hasher.update(bp.as_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// Groups matrix visual diffs by `(file, test_title, snapshot_name, base_project)` in stable
/// first-seen order. Returns an empty vector when no items carry matrix metadata.
pub(crate) fn compute_matrix_groups(items: &[VisualDiffItem]) -> Vec<VisualMatrixGroup> {
    if !items.iter().any(|i| i.matrix.is_some()) {
        return Vec::new();
    }

    let mut groups: Vec<VisualMatrixGroup> = Vec::new();
    let mut index_by_key: HashMap<(String, String, String, Option<String>), usize> = HashMap::new();

    for item in items {
        let snap = item.snapshot_name.clone().or_else(|| {
            derive_snapshot_name(
                &item.expected_path,
                &item.project,
                item.matrix.as_ref().map(|m| m.id.as_str()),
            )
        });
        let snap_key = snap.clone().unwrap_or_default();
        let base_project = item
            .matrix
            .as_ref()
            .and_then(|m| m.base_project.clone());
        let tuple_key = (
            item.file.clone(),
            item.test_title.clone(),
            snap_key.clone(),
            base_project.clone(),
        );

        let group_idx = if let Some(&idx) = index_by_key.get(&tuple_key) {
            idx
        } else {
            let idx = groups.len();
            index_by_key.insert(tuple_key, idx);
            groups.push(VisualMatrixGroup {
                group_key: compute_group_key(
                    &item.file,
                    &item.test_title,
                    &snap_key,
                    base_project.as_deref(),
                ),
                test_title: item.test_title.clone(),
                file: item.file.clone(),
                line: item.line,
                snapshot_name: snap,
                base_project,
                item_ids: Vec::new(),
                pending: 0,
                accepted: 0,
                rejected: 0,
            });
            idx
        };

        let grp = &mut groups[group_idx];
        grp.item_ids.push(item.id.clone());
        match item.status {
            VisualReviewStatus::Pending => grp.pending += 1,
            VisualReviewStatus::Accepted => grp.accepted += 1,
            VisualReviewStatus::Rejected => grp.rejected += 1,
        }
    }

    groups
}

/// Builds the JSON payload emitted by `playright review --json`.
/// Non-matrix manifests serialize identically to `VisualReviewManifest`; matrix manifests
/// additionally include `matrix_groups` for structured side-by-side grouping.
pub(crate) fn review_json_payload(manifest: &VisualReviewManifest) -> anyhow::Result<Value> {
    let mut val = serde_json::to_value(manifest)?;
    let groups = compute_matrix_groups(&manifest.items);
    if let Some(obj) = val.as_object_mut().filter(|_| !groups.is_empty()) {
        obj.insert("matrix_groups".to_string(), serde_json::to_value(&groups)?);
    }
    Ok(val)
}

/// Builds a `VisualReviewManifest` from test results containing `diff_paths`.
/// Excludes tests that subsequently passed on retry.
pub(crate) fn build_visual_manifest(
    workspace_root: &Path,
    results: &[TestResultEvent],
) -> VisualReviewManifest {
    build_visual_manifest_with_matrix(workspace_root, results, &HashMap::new())
}

/// Builds a `VisualReviewManifest` with optional per-project matrix cell metadata.
/// Excludes tests that subsequently passed on retry.
pub(crate) fn build_visual_manifest_with_matrix(
    workspace_root: &Path,
    results: &[TestResultEvent],
    matrix_cells_by_project: &HashMap<String, MatrixCellMeta>,
) -> VisualReviewManifest {
    let ws_canon = fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let mut passed_tests: HashSet<(String, String, String)> = HashSet::new();
    for r in results {
        if r.status == "passed" {
            let raw_title = if r.title_path.is_empty() {
                r.title.clone()
            } else {
                r.title_path.join(" > ")
            };
            let test_title = crate::format::redact_url_secrets(&raw_title);
            passed_tests.insert((r.file.clone(), test_title, r.project_name.clone()));
        }
    }

    let mut items: Vec<VisualDiffItem> = Vec::new();
    let mut index_by_id: HashMap<String, usize> = HashMap::new();

    for r in results {
        if r.status == "passed" {
            continue;
        }
        let Some(ref dp) = r.diff_paths else {
            continue;
        };
        let raw_title = if r.title_path.is_empty() {
            r.title.clone()
        } else {
            r.title_path.join(" > ")
        };
        let test_title = crate::format::redact_url_secrets(&raw_title);
        if passed_tests.contains(&(r.file.clone(), test_title.clone(), r.project_name.clone())) {
            continue;
        }
        let error_message = r
            .error_message
            .as_deref()
            .map(crate::format::redact_url_secrets);
        let id = compute_item_id(&r.file, &test_title, &r.project_name, &dp.expected);

        let exp_valid = validate_expected_path(&ws_canon, &dp.expected).ok();
        let is_new_baseline = exp_valid.as_ref().is_some_and(|p| !p.exists());
        let act_valid = validate_source_image_path(&[ws_canon.as_path()], &dp.actual).ok();
        let metrics = match (&exp_valid, &act_valid) {
            (Some(exp_p), Some(act_p)) => compute_image_metrics(exp_p, act_p),
            (None, Some(act_p)) => compute_image_metrics(Path::new(""), act_p),
            _ => ImageMetrics::default(),
        };

        let (matrix, snapshot_name) = match matrix_cells_by_project.get(&r.project_name) {
            Some(meta) => {
                let cell = VisualMatrixCell {
                    id: meta.id.clone(),
                    viewport: meta.viewport.clone(),
                    width: meta.width,
                    height: meta.height,
                    theme: meta.theme.clone(),
                    engine: meta.engine.clone(),
                    base_project: meta.base_project.clone(),
                };
                let snap = derive_snapshot_name(&dp.expected, &r.project_name, Some(&meta.id));
                (Some(cell), snap)
            }
            None => (None, None),
        };

        let item = VisualDiffItem {
            id: id.clone(),
            test_title,
            file: r.file.clone(),
            line: r.line,
            project: r.project_name.clone(),
            error_message,
            expected_path: dp.expected.clone(),
            actual_path: dp.actual.clone(),
            diff_path: dp.diff.clone(),
            is_new_baseline,
            expected_size: metrics.expected_size,
            actual_size: metrics.actual_size,
            diff_pixels: metrics.diff_pixels,
            diff_ratio: metrics.diff_ratio,
            status: VisualReviewStatus::Pending,
            backup_path: None,
            backup_was_missing: false,
            matrix,
            snapshot_name,
        };

        if let Some(&idx) = index_by_id.get(&id) {
            items[idx] = item;
        } else {
            index_by_id.insert(id, items.len());
            items.push(item);
        }
    }

    let matrix = summarize_matrix_from_items(&items);
    VisualReviewManifest {
        version: VISUAL_MANIFEST_VERSION,
        generated_at_ms: now_unix_ms(),
        workspace_root: ws_canon.to_string_lossy().to_string(),
        matrix,
        items,
    }
}

/// Atomically persists `test-results/.playright-visual.json` whenever any failed result has `diff_paths`.
/// Removes any stale `.playright-visual.json` when a run completes with 0 visual diffs.
/// Returns the number of visual diff items recorded.
#[allow(dead_code)]
pub(crate) fn save_visual_manifest(
    results_dir: &Path,
    workspace_root: &Path,
    results: &[TestResultEvent],
) -> usize {
    save_visual_manifest_with_matrix(results_dir, workspace_root, results, &HashMap::new())
}

/// Atomically persists `test-results/.playright-visual.json` with optional matrix metadata.
/// Removes any stale `.playright-visual.json` when a run completes with 0 visual diffs.
/// Returns the number of visual diff items recorded.
pub(crate) fn save_visual_manifest_with_matrix(
    results_dir: &Path,
    workspace_root: &Path,
    results: &[TestResultEvent],
    matrix_cells_by_project: &HashMap<String, MatrixCellMeta>,
) -> usize {
    let path = results_dir.join(VISUAL_MANIFEST_FILENAME);
    let manifest =
        build_visual_manifest_with_matrix(workspace_root, results, matrix_cells_by_project);
    let count = manifest.items.len();
    if count == 0 {
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.file_type().is_file() {
                let _ = fs::remove_file(&path);
            }
        }
        return 0;
    }
    if let Ok(json) = serde_json::to_string_pretty(&manifest) {
        let _ = write_atomic(&path, json.as_bytes());
    }
    count
}

fn resolve_manifest_input_path(cwd: &Path, path_arg: Option<&Path>) -> PathBuf {
    let Some(raw) = path_arg else {
        return cwd.join(DEFAULT_VISUAL_MANIFEST);
    };
    let candidate = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        cwd.join(raw)
    };
    if candidate.is_dir() {
        let direct = candidate.join(VISUAL_MANIFEST_FILENAME);
        if direct.is_file() {
            return direct;
        }
        let nested = candidate.join(DEFAULT_VISUAL_MANIFEST);
        if nested.is_file() {
            return nested;
        }
        let results = candidate.join("results.json");
        if results.is_file() {
            return results;
        }
        return direct;
    }
    candidate
}

/// Anchors the effective workspace containment root strictly to `cwd_canon`.
/// Untrusted `manifest.workspace_root` values outside `cwd_canon` (e.g. `"/"`) are ignored.
pub(crate) fn anchor_workspace_root(cwd_canon: &Path, manifest_workspace_root: &str) -> PathBuf {
    let trimmed = manifest_workspace_root.trim();
    if trimmed.is_empty() {
        return cwd_canon.to_path_buf();
    }
    let candidate = PathBuf::from(trimmed);
    if let Ok(canon) = fs::canonicalize(&candidate) {
        if canon.starts_with(cwd_canon) {
            return canon;
        }
    }
    cwd_canon.to_path_buf()
}

/// Loads a `VisualReviewManifest` from either `.playright-visual.json` or a PlayRight `results.json`.
/// Returns `(manifest, persist_path)` where `persist_path` is where status mutations are saved.
pub(crate) fn load_visual_manifest(
    cwd: &Path,
    input_path: &Path,
) -> anyhow::Result<(VisualReviewManifest, PathBuf)> {
    let cwd_canon = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let raw = fs::read_to_string(input_path).with_context(|| {
        format!(
            "failed to read visual diff manifest at {} (run `playright test` first or pass an explicit manifest / results.json path)",
            input_path.display()
        )
    })?;

    let parsed_val: Value = serde_json::from_str(&raw).with_context(|| {
        format!(
            "could not parse {} as valid JSON",
            input_path.display()
        )
    })?;

    if parsed_val.get("items").is_some() {
        let mut manifest: VisualReviewManifest =
            serde_json::from_value(parsed_val).with_context(|| {
                format!(
                    "could not parse {} as a PlayRight visual review manifest",
                    input_path.display()
                )
            })?;
        let anchored = anchor_workspace_root(&cwd_canon, &manifest.workspace_root);
        manifest.workspace_root = anchored.to_string_lossy().to_string();
        if manifest.matrix.is_none() {
            manifest.matrix = summarize_matrix_from_items(&manifest.items);
        }
        for item in &mut manifest.items {
            if item.matrix.is_some() && item.snapshot_name.is_none() {
                item.snapshot_name = derive_snapshot_name(
                    &item.expected_path,
                    &item.project,
                    item.matrix.as_ref().map(|m| m.id.as_str()),
                );
            }
        }
        backfill_manifest_metrics(&anchored, &mut manifest);
        return Ok((manifest, input_path.to_path_buf()));
    }

    #[derive(Deserialize)]
    struct JsonTestReport {
        tests: Vec<TestResultEvent>,
    }
    if let Ok(report) = serde_json::from_value::<JsonTestReport>(parsed_val) {
        let manifest = build_visual_manifest(&cwd_canon, &report.tests);
        let persist_path = input_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join(VISUAL_MANIFEST_FILENAME))
            .unwrap_or_else(|| cwd_canon.join(DEFAULT_VISUAL_MANIFEST));
        return Ok((manifest, persist_path));
    }

    bail!(
        "could not parse {} as a PlayRight visual review manifest or results.json report",
        input_path.display()
    );
}

fn backfill_manifest_metrics(ws_canon: &Path, manifest: &mut VisualReviewManifest) {
    for item in &mut manifest.items {
        let needs_metrics = item.expected_size.is_none()
            || item.actual_size.is_none()
            || (!item.is_new_baseline && (item.diff_pixels.is_none() || item.diff_ratio.is_none()));
        if !needs_metrics {
            continue;
        }
        let Ok(act_valid) = validate_source_image_path(&[ws_canon], &item.actual_path) else {
            continue;
        };
        let exp_valid = validate_source_image_path(&[ws_canon], &item.expected_path).ok();
        let exp_ref = exp_valid.as_deref().unwrap_or_else(|| Path::new(""));
        let metrics = compute_image_metrics(exp_ref, &act_valid);
        if item.expected_size.is_none() {
            item.expected_size = metrics.expected_size;
        }
        if item.actual_size.is_none() {
            item.actual_size = metrics.actual_size;
        }
        if item.diff_pixels.is_none() {
            item.diff_pixels = metrics.diff_pixels;
        }
        if item.diff_ratio.is_none() {
            item.diff_ratio = metrics.diff_ratio;
        }
    }
}

fn is_allowed_image_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "webp" | "jpg" | "jpeg"
            )
        })
}

fn image_mime_type(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "webp" => Some("image/webp"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        _ => None,
    }
}

fn normalize_lexical(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    let is_abs = path.is_absolute();
    let mut normal_depth: usize = 0;
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if normal_depth > 0 {
                    out.pop();
                    normal_depth -= 1;
                } else if !is_abs {
                    return None;
                }
            }
            Component::Normal(seg) => {
                out.push(seg);
                normal_depth += 1;
            }
        }
    }
    Some(out)
}

fn resolve_relative_under_root(root_canon: &Path, raw: &str) -> Result<PathBuf, String> {
    if raw.is_empty() || raw.contains('\0') {
        return Err("invalid empty or NUL-containing path".to_string());
    }
    let p = Path::new(raw);
    if p.is_relative() {
        let rel = normalize_lexical(p).ok_or_else(|| "path escapes workspace root".to_string())?;
        if rel.as_os_str().is_empty() {
            return Err("path resolves to workspace root directory".to_string());
        }
        return Ok(rel);
    }

    let norm = normalize_lexical(p).ok_or_else(|| "invalid path".to_string())?;
    if let Some(rel) = norm
        .strip_prefix(root_canon)
        .ok()
        .filter(|r| !r.as_os_str().is_empty())
    {
        return Ok(rel.to_path_buf());
    }

    // Handle OS-level symlink aliases above the workspace root (e.g. /var -> /private/var on macOS).
    for anc in norm.ancestors().skip(1) {
        if fs::canonicalize(anc).ok().as_deref() == Some(root_canon) {
            if let Some(rel) = norm
                .strip_prefix(anc)
                .ok()
                .filter(|r| !r.as_os_str().is_empty())
            {
                return Ok(rel.to_path_buf());
            }
            break;
        }
    }

    Err("path is outside allowed root directory".to_string())
}

fn validate_image_path_under_root(
    root_canon: &Path,
    raw: &str,
    must_exist: bool,
) -> Result<PathBuf, PathValidationError> {
    let rel = resolve_relative_under_root(root_canon, raw)
        .map_err(PathValidationError::Forbidden)?;
    if !is_allowed_image_ext(&rel) {
        return Err(PathValidationError::Forbidden(
            "unsupported file extension (allowed: .png, .webp, .jpg, .jpeg)".to_string(),
        ));
    }

    let comps: Vec<_> = rel.components().collect();
    if comps.is_empty() {
        return Err(PathValidationError::Forbidden(
            "empty relative path".to_string(),
        ));
    }

    let mut cur = root_canon.to_path_buf();
    let mut deepest_existing: PathBuf = root_canon.to_path_buf();
    for (idx, comp) in comps.iter().enumerate() {
        let is_last = idx + 1 == comps.len();
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(PathValidationError::Forbidden(
                        "refusing symlink in target or parent chain".to_string(),
                    ));
                }
                if is_last {
                    if !meta.file_type().is_file() {
                        return Err(PathValidationError::Forbidden(
                            "target path is not a regular file".to_string(),
                        ));
                    }
                } else if !meta.file_type().is_dir() {
                    return Err(PathValidationError::Forbidden(
                        "parent path component is not a directory".to_string(),
                    ));
                }
                deepest_existing = cur.clone();
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if must_exist {
                    return Err(PathValidationError::NotFound(
                        "image file not found".to_string(),
                    ));
                }
                break;
            }
            Err(e) => {
                return Err(PathValidationError::Forbidden(format!(
                    "could not inspect path: {e}"
                )));
            }
        }
    }

    let canon_existing = fs::canonicalize(&deepest_existing)
        .map_err(|e| PathValidationError::Forbidden(format!("could not canonicalize path: {e}")))?;
    if !canon_existing.starts_with(root_canon) {
        return Err(PathValidationError::Forbidden(
            "canonical path escapes workspace root".to_string(),
        ));
    }

    Ok(root_canon.join(rel))
}

/// Validates a destination baseline (`expected_path`) strictly inside `workspace_canon`.
/// The target file (and its parent dirs) may not exist yet, but every existing segment
/// in the parent chain and target must be non-symlink and inside `workspace_canon`.
pub(crate) fn validate_expected_path(workspace_canon: &Path, raw: &str) -> Result<PathBuf, String> {
    validate_image_path_under_root(workspace_canon, raw, false).map_err(|e| e.to_string())
}

/// Validates an existing source image (`actual_path`, `diff_path`, backup, or existing `expected_path`)
/// inside any of `allowed_roots` (typically `[workspace_canon, results_dir_canon]`).
/// Preserves `NotFound` over `Forbidden` when the path is valid under one root but does not exist.
pub(crate) fn validate_source_image_path(
    allowed_roots: &[&Path],
    raw: &str,
) -> Result<PathBuf, PathValidationError> {
    let mut saw_not_found: Option<PathValidationError> = None;
    let mut last_err = PathValidationError::Forbidden(
        "path is outside allowed workspace root".to_string(),
    );
    for root in allowed_roots {
        match validate_image_path_under_root(root, raw, true) {
            Ok(p) => return Ok(p),
            Err(e @ PathValidationError::NotFound(_)) => {
                saw_not_found = Some(e);
            }
            Err(e) => {
                last_err = e;
            }
        }
    }
    Err(saw_not_found.unwrap_or(last_err))
}

fn is_valid_item_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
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

fn persist_manifest(manifest_path: &Path, manifest: &VisualReviewManifest) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec_pretty(manifest)?;
    write_atomic(manifest_path, &bytes)
}

fn accept_item_sync(
    workspace_canon: &Path,
    results_dir_canon: &Path,
    item: &mut VisualDiffItem,
) -> Result<(), String> {
    if item.status == VisualReviewStatus::Accepted {
        return Ok(());
    }
    if !is_valid_item_id(&item.id) {
        return Err("invalid item id".to_string());
    }

    let allowed_roots = [workspace_canon, results_dir_canon];
    let actual_resolved = validate_source_image_path(&allowed_roots, &item.actual_path)
        .map_err(|e| format!("invalid actual image path: {e}"))?;
    let expected_resolved = validate_expected_path(workspace_canon, &item.expected_path)
        .map_err(|e| format!("invalid expected baseline path: {e}"))?;

    let actual_bytes =
        fs::read(&actual_resolved).map_err(|e| format!("failed to read actual image: {e}"))?;

    if expected_resolved.exists() {
        let orig_bytes = fs::read(&expected_resolved)
            .map_err(|e| format!("failed to read existing baseline for backup: {e}"))?;
        let ext = expected_resolved
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_else(|| "png".to_string());
        let backup_dir = results_dir_canon.join(VISUAL_BACKUP_DIRNAME);
        if let Ok(meta) = fs::symlink_metadata(&backup_dir) {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err("backup directory is a symlink or non-directory".to_string());
            }
        }
        fs::create_dir_all(&backup_dir)
            .map_err(|e| format!("failed to create backup directory: {e}"))?;
        let backup_file = backup_dir.join(format!("{}.{ext}", item.id));
        if let Ok(meta) = fs::symlink_metadata(&backup_file) {
            if meta.file_type().is_symlink() {
                return Err("refusing symlinked backup file".to_string());
            }
        }
        write_atomic(&backup_file, &orig_bytes)
            .map_err(|e| format!("failed to write baseline backup: {e}"))?;
        item.backup_path = Some(backup_file.to_string_lossy().to_string());
        item.backup_was_missing = false;
    } else {
        item.backup_path = None;
        item.backup_was_missing = true;
    }

    // Re-verify expected_path parent chain immediately before creating parent dirs and writing.
    let expected_resolved = validate_expected_path(workspace_canon, &item.expected_path)
        .map_err(|e| format!("invalid expected baseline path: {e}"))?;
    write_atomic(&expected_resolved, &actual_bytes)
        .map_err(|e| format!("failed to write accepted baseline: {e}"))?;

    item.status = VisualReviewStatus::Accepted;
    Ok(())
}

fn undo_item_sync(
    workspace_canon: &Path,
    results_dir_canon: &Path,
    item: &mut VisualDiffItem,
) -> Result<(), String> {
    match item.status {
        VisualReviewStatus::Pending => return Ok(()),
        VisualReviewStatus::Rejected => {
            item.status = VisualReviewStatus::Pending;
            return Ok(());
        }
        VisualReviewStatus::Accepted => {}
    }

    let expected_resolved = validate_expected_path(workspace_canon, &item.expected_path)
        .map_err(|e| format!("invalid expected baseline path: {e}"))?;

    if item.backup_was_missing {
        if let Ok(meta) = fs::symlink_metadata(&expected_resolved) {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err("refusing to remove non-regular or symlinked baseline".to_string());
            }
            fs::remove_file(&expected_resolved)
                .map_err(|e| format!("failed to remove newly created baseline: {e}"))?;
        }
    } else if let Some(ref bp) = item.backup_path {
        let backup_dir = results_dir_canon.join(VISUAL_BACKUP_DIRNAME);
        let dir_meta = fs::symlink_metadata(&backup_dir)
            .map_err(|e| format!("invalid backup directory: {e}"))?;
        if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
            return Err("backup directory is a symlink or non-directory".to_string());
        }
        let backup_dir_canon = fs::canonicalize(&backup_dir)
            .map_err(|e| format!("could not canonicalize backup directory: {e}"))?;
        if !backup_dir_canon.starts_with(results_dir_canon) {
            return Err("backup directory escapes results directory".to_string());
        }
        let backup_resolved = validate_source_image_path(&[backup_dir_canon.as_path()], bp)
            .map_err(|e| format!("invalid backup path: {e}"))?;
        let backup_bytes =
            fs::read(&backup_resolved).map_err(|e| format!("failed to read backup image: {e}"))?;
        write_atomic(&expected_resolved, &backup_bytes)
            .map_err(|e| format!("failed to restore baseline from backup: {e}"))?;
        let _ = fs::remove_file(&backup_resolved);
    } else {
        return Err("cannot undo accepted baseline: backup metadata missing".to_string());
    }

    item.status = VisualReviewStatus::Pending;
    item.backup_path = None;
    item.backup_was_missing = false;
    Ok(())
}

fn state_payload(ctx: &ReviewServerCtx, manifest: &VisualReviewManifest) -> Value {
    let mut pending = 0usize;
    let mut accepted = 0usize;
    let mut rejected = 0usize;
    let mut projects_set: BTreeSet<String> = BTreeSet::new();

    for item in &manifest.items {
        match item.status {
            VisualReviewStatus::Pending => pending += 1,
            VisualReviewStatus::Accepted => accepted += 1,
            VisualReviewStatus::Rejected => rejected += 1,
        }
        if !item.project.trim().is_empty() {
            projects_set.insert(item.project.clone());
        }
    }

    let workspace_name = ctx
        .workspace_canon
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace");

    let matrix_groups = compute_matrix_groups(&manifest.items);

    let mut payload = json!({
        "version": manifest.version,
        "generated_at_ms": manifest.generated_at_ms,
        "workspace_root": manifest.workspace_root,
        "workspace_name": workspace_name,
        "manifest_path": ctx.manifest_path.to_string_lossy(),
        "counts": {
            "total": manifest.items.len(),
            "pending": pending,
            "accepted": accepted,
            "rejected": rejected,
        },
        "projects": projects_set.into_iter().collect::<Vec<_>>(),
        "items": manifest.items,
    });
    if let Some(obj) = payload.as_object_mut() {
        if let Some(ref matrix) = manifest.matrix {
            obj.insert("matrix".to_string(), json!(matrix));
        }
        if !matrix_groups.is_empty() {
            obj.insert("matrix_groups".to_string(), json!(matrix_groups));
        }
    }
    payload
}

/// Runs `playright review [path] [--host] [--port] [--no-open] [--json]`.
pub async fn run_review_command(opts: ReviewCmdOpts) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let cwd_canon = fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
    let input_path = resolve_manifest_input_path(&cwd_canon, opts.path.as_deref());
    let cwd_for_load = cwd_canon.clone();
    let (manifest, manifest_path) =
        tokio::task::spawn_blocking(move || load_visual_manifest(&cwd_for_load, &input_path))
            .await
            .map_err(|e| anyhow::anyhow!("manifest loader worker failed: {e}"))??;

    if opts.json {
        let payload = review_json_payload(&manifest)?;
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    let workspace_canon = anchor_workspace_root(&cwd_canon, &manifest.workspace_root);

    let results_dir_raw = manifest_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| workspace_canon.join("test-results"));
    let _ = fs::create_dir_all(&results_dir_raw);
    let results_dir_canon = fs::canonicalize(&results_dir_raw).unwrap_or(results_dir_raw);

    let listener = match TcpListener::bind((opts.host.as_str(), opts.port)).await {
        Ok(l) => l,
        Err(_) if opts.port != 0 => TcpListener::bind((opts.host.as_str(), 0))
            .await
            .with_context(|| {
                format!(
                    "failed to bind Visual Review server on {} (port {} or ephemeral)",
                    opts.host, opts.port
                )
            })?,
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "failed to bind Visual Review server on {}:{}",
                    opts.host, opts.port
                )
            });
        }
    };

    let bound_port = listener.local_addr()?.port();
    let bind_url = format_host_url(&opts.host, bound_port);
    let open_url = browser_open_url(&opts.host, bound_port);

    if open_url != bind_url {
        println!(
            "PlayRight Visual Review listening on {open_url} (bound to {bind_url}). Press Ctrl+C to quit."
        );
    } else {
        println!("PlayRight Visual Review listening on {bind_url}. Press Ctrl+C to quit.");
    }
    let _ = std::io::stdout().flush();

    let env_no_open = std::env::var("PLAYRIGHT_REVIEW_NO_OPEN")
        .is_ok_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"));
    if !opts.no_open && !env_no_open && !is_headless_or_ci() {
        open_in_os_browser(&open_url);
    }

    let ctx = Arc::new(ReviewServerCtx {
        workspace_canon,
        results_dir_canon,
        manifest_path,
        bound_host: opts.host,
        bound_port,
        state: Mutex::new(ReviewState { manifest }),
    });

    let conn_sem = Arc::new(Semaphore::new(REVIEW_CONN_LIMIT));
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let server_ctx = Arc::clone(&ctx);
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = tokio::time::timeout(
                        Duration::from_secs(REVIEW_REQUEST_TIMEOUT_SECS),
                        handle_http(stream, server_ctx),
                    )
                    .await;
                });
            }
        }
    }

    Ok(())
}

async fn handle_http(mut stream: TcpStream, ctx: Arc<ReviewServerCtx>) -> anyhow::Result<()> {
    let (method, target, headers, body) = match read_http_request(&mut stream).await? {
        ReadReqOutcome::Eof => return Ok(()),
        ReadReqOutcome::BadRequest(msg) => {
            write_json_resp(&mut stream, "400 Bad Request", &json!({ "error": msg })).await?;
            return Ok(());
        }
        ReadReqOutcome::PayloadTooLarge => {
            write_json_resp(
                &mut stream,
                "413 Payload Too Large",
                &json!({ "error": "request body too large" }),
            )
            .await?;
            return Ok(());
        }
        ReadReqOutcome::Request {
            method,
            target,
            headers,
            body,
        } => (method, target, headers, body),
    };

    let (path, _query) = target.split_once('?').unwrap_or((target.as_str(), ""));

    if !is_allowed_host_header(&headers, &ctx.bound_host, ctx.bound_port) {
        write_json_resp(
            &mut stream,
            "403 Forbidden",
            &json!({ "error": "invalid Host header rejected" }),
        )
        .await?;
        return Ok(());
    }

    if method == "POST" && !is_allowed_post_origin(&headers, &ctx.bound_host, ctx.bound_port) {
        write_json_resp(
            &mut stream,
            "403 Forbidden",
            &json!({ "error": "cross-origin POST rejected" }),
        )
        .await?;
        return Ok(());
    }

    if method == "GET" {
        if path == "/" {
            write_http_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                &[
                    ("Content-Security-Policy", REVIEW_CSP),
                    ("Cache-Control", "no-store"),
                ],
                REVIEW_HTML.as_bytes(),
            )
            .await?;
            return Ok(());
        }
        if path == "/api/state" {
            let st = ctx.state.lock().await;
            let payload = state_payload(&ctx, &st.manifest);
            drop(st);
            write_json_resp(&mut stream, "200 OK", &payload).await?;
            return Ok(());
        }
        if let Some(rest) = path.strip_prefix("/api/image/") {
            return handle_get_image(&mut stream, &ctx, rest).await;
        }
        write_json_resp(
            &mut stream,
            "404 Not Found",
            &json!({ "error": format!("not found: GET {path}") }),
        )
        .await?;
        return Ok(());
    }

    if method == "POST" {
        match path {
            "/api/accept" => {
                let req: ItemIdRequest = match serde_json::from_slice(&body) {
                    Ok(v) => v,
                    Err(e) => {
                        write_json_resp(
                            &mut stream,
                            "400 Bad Request",
                            &json!({ "error": format!("invalid JSON body: {e}") }),
                        )
                        .await?;
                        return Ok(());
                    }
                };
                let mut st = ctx.state.lock().await;
                let Some(idx) = st.manifest.items.iter().position(|i| i.id == req.id) else {
                    drop(st);
                    write_json_resp(
                        &mut stream,
                        "404 Not Found",
                        &json!({ "error": format!("diff item not found: {}", req.id) }),
                    )
                    .await?;
                    return Ok(());
                };
                let mut item_clone = st.manifest.items[idx].clone();
                let ws = ctx.workspace_canon.clone();
                let rd = ctx.results_dir_canon.clone();
                let res = tokio::task::spawn_blocking(move || {
                    accept_item_sync(&ws, &rd, &mut item_clone).map(|()| item_clone)
                })
                .await
                .map_err(|e| anyhow::anyhow!("accept worker failed: {e}"))?;
                match res {
                    Ok(updated_item) => {
                        st.manifest.items[idx] = updated_item;
                        let manifest_clone = st.manifest.clone();
                        let mp = ctx.manifest_path.clone();
                        let save_res =
                            tokio::task::spawn_blocking(move || persist_manifest(&mp, &manifest_clone))
                                .await
                                .map_err(|e| anyhow::anyhow!("persist worker failed: {e}"))?;
                        if let Err(err) = save_res {
                            drop(st);
                            write_json_resp(
                                &mut stream,
                                "500 Internal Server Error",
                                &json!({ "error": format!("failed to persist manifest: {err}") }),
                            )
                            .await?;
                            return Ok(());
                        }
                        let payload = state_payload(&ctx, &st.manifest);
                        drop(st);
                        write_json_resp(&mut stream, "200 OK", &payload).await?;
                    }
                    Err(msg) => {
                        drop(st);
                        write_json_resp(
                            &mut stream,
                            "400 Bad Request",
                            &json!({ "error": msg }),
                        )
                        .await?;
                    }
                }
                return Ok(());
            }
            "/api/reject" => {
                let req: ItemIdRequest = match serde_json::from_slice(&body) {
                    Ok(v) => v,
                    Err(e) => {
                        write_json_resp(
                            &mut stream,
                            "400 Bad Request",
                            &json!({ "error": format!("invalid JSON body: {e}") }),
                        )
                        .await?;
                        return Ok(());
                    }
                };
                let mut st = ctx.state.lock().await;
                let Some(idx) = st.manifest.items.iter().position(|i| i.id == req.id) else {
                    drop(st);
                    write_json_resp(
                        &mut stream,
                        "404 Not Found",
                        &json!({ "error": format!("diff item not found: {}", req.id) }),
                    )
                    .await?;
                    return Ok(());
                };
                if st.manifest.items[idx].status == VisualReviewStatus::Accepted {
                    drop(st);
                    write_json_resp(
                        &mut stream,
                        "409 Conflict",
                        &json!({ "error": "item is already accepted; undo first before rejecting" }),
                    )
                    .await?;
                    return Ok(());
                }
                let mut manifest_clone = st.manifest.clone();
                manifest_clone.items[idx].status = VisualReviewStatus::Rejected;
                let mp = ctx.manifest_path.clone();
                let save_res =
                    tokio::task::spawn_blocking(move || persist_manifest(&mp, &manifest_clone))
                        .await
                        .map_err(|e| anyhow::anyhow!("persist worker failed: {e}"))?;
                if let Err(err) = save_res {
                    drop(st);
                    write_json_resp(
                        &mut stream,
                        "500 Internal Server Error",
                        &json!({ "error": format!("failed to persist manifest: {err}") }),
                    )
                    .await?;
                    return Ok(());
                }
                st.manifest.items[idx].status = VisualReviewStatus::Rejected;
                let payload = state_payload(&ctx, &st.manifest);
                drop(st);
                write_json_resp(&mut stream, "200 OK", &payload).await?;
                return Ok(());
            }
            "/api/undo" => {
                let req: ItemIdRequest = match serde_json::from_slice(&body) {
                    Ok(v) => v,
                    Err(e) => {
                        write_json_resp(
                            &mut stream,
                            "400 Bad Request",
                            &json!({ "error": format!("invalid JSON body: {e}") }),
                        )
                        .await?;
                        return Ok(());
                    }
                };
                let mut st = ctx.state.lock().await;
                let Some(idx) = st.manifest.items.iter().position(|i| i.id == req.id) else {
                    drop(st);
                    write_json_resp(
                        &mut stream,
                        "404 Not Found",
                        &json!({ "error": format!("diff item not found: {}", req.id) }),
                    )
                    .await?;
                    return Ok(());
                };
                let mut item_clone = st.manifest.items[idx].clone();
                let ws = ctx.workspace_canon.clone();
                let rd = ctx.results_dir_canon.clone();
                let res = tokio::task::spawn_blocking(move || {
                    undo_item_sync(&ws, &rd, &mut item_clone).map(|()| item_clone)
                })
                .await
                .map_err(|e| anyhow::anyhow!("undo worker failed: {e}"))?;
                match res {
                    Ok(updated_item) => {
                        st.manifest.items[idx] = updated_item;
                        let manifest_clone = st.manifest.clone();
                        let mp = ctx.manifest_path.clone();
                        let save_res =
                            tokio::task::spawn_blocking(move || persist_manifest(&mp, &manifest_clone))
                                .await
                                .map_err(|e| anyhow::anyhow!("persist worker failed: {e}"))?;
                        if let Err(err) = save_res {
                            drop(st);
                            write_json_resp(
                                &mut stream,
                                "500 Internal Server Error",
                                &json!({ "error": format!("failed to persist manifest: {err}") }),
                            )
                            .await?;
                            return Ok(());
                        }
                        let payload = state_payload(&ctx, &st.manifest);
                        drop(st);
                        write_json_resp(&mut stream, "200 OK", &payload).await?;
                    }
                    Err(msg) => {
                        drop(st);
                        write_json_resp(
                            &mut stream,
                            "400 Bad Request",
                            &json!({ "error": msg }),
                        )
                        .await?;
                    }
                }
                return Ok(());
            }
            "/api/accept-all" => {
                let req: AcceptAllRequest = if body.is_empty() {
                    AcceptAllRequest::default()
                } else {
                    match serde_json::from_slice(&body) {
                        Ok(v) => v,
                        Err(e) => {
                            write_json_resp(
                                &mut stream,
                                "400 Bad Request",
                                &json!({ "error": format!("invalid JSON body: {e}") }),
                            )
                            .await?;
                            return Ok(());
                        }
                    }
                };
                let filter_project = req
                    .project
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let filter_viewport = req
                    .viewport
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let filter_theme = req
                    .theme
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let filter_engine = req
                    .engine
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let filter_ids: Option<HashSet<String>> = req.ids.map(|ids| {
                    ids.into_iter()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                });

                let mut st = ctx.state.lock().await;
                let mut items_clone = st.manifest.items.clone();
                let ws = ctx.workspace_canon.clone();
                let rd = ctx.results_dir_canon.clone();
                let batch_res = tokio::task::spawn_blocking(move || {
                    let mut accepted_count = 0usize;
                    let mut errors: Vec<String> = Vec::new();
                    for item in &mut items_clone {
                        if item.status != VisualReviewStatus::Pending {
                            continue;
                        }
                        if let Some(ref proj) = filter_project {
                            if &item.project != proj {
                                continue;
                            }
                        }
                        if filter_viewport.as_deref().is_some_and(|vp| {
                            item.matrix.as_ref().map(|m| m.viewport.as_str()) != Some(vp)
                        }) {
                            continue;
                        }
                        if filter_theme.as_deref().is_some_and(|th| {
                            item.matrix.as_ref().map(|m| m.theme.as_str()) != Some(th)
                        }) {
                            continue;
                        }
                        if filter_engine.as_deref().is_some_and(|en| {
                            item.matrix.as_ref().map(|m| m.engine.as_str()) != Some(en)
                        }) {
                            continue;
                        }
                        if filter_ids
                            .as_ref()
                            .is_some_and(|ids| !ids.contains(&item.id))
                        {
                            continue;
                        }
                        match accept_item_sync(&ws, &rd, item) {
                            Ok(()) => accepted_count += 1,
                            Err(e) => errors.push(format!("{}: {e}", item.id)),
                        }
                    }
                    (items_clone, accepted_count, errors)
                })
                .await
                .map_err(|e| anyhow::anyhow!("accept-all worker failed: {e}"))?;

                let (updated_items, accepted_count, errors) = batch_res;
                st.manifest.items = updated_items;
                let manifest_clone = st.manifest.clone();
                let mp = ctx.manifest_path.clone();
                let save_res =
                    tokio::task::spawn_blocking(move || persist_manifest(&mp, &manifest_clone))
                        .await
                        .map_err(|e| anyhow::anyhow!("persist worker failed: {e}"))?;
                if let Err(err) = save_res {
                    drop(st);
                    write_json_resp(
                        &mut stream,
                        "500 Internal Server Error",
                        &json!({ "error": format!("failed to persist manifest: {err}") }),
                    )
                    .await?;
                    return Ok(());
                }
                let mut payload = state_payload(&ctx, &st.manifest);
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("accepted_count".to_string(), json!(accepted_count));
                    if !errors.is_empty() {
                        obj.insert("errors".to_string(), json!(errors));
                    }
                }
                drop(st);
                write_json_resp(&mut stream, "200 OK", &payload).await?;
                return Ok(());
            }
            _ => {
                write_json_resp(
                    &mut stream,
                    "404 Not Found",
                    &json!({ "error": format!("not found: POST {path}") }),
                )
                .await?;
                return Ok(());
            }
        }
    }

    write_json_resp(
        &mut stream,
        "405 Method Not Allowed",
        &json!({ "error": format!("method not allowed: {method}") }),
    )
    .await?;
    Ok(())
}

async fn handle_get_image(
    stream: &mut TcpStream,
    ctx: &ReviewServerCtx,
    rest: &str,
) -> anyhow::Result<()> {
    let Some((id, kind)) = rest.split_once('/') else {
        write_json_resp(
            stream,
            "400 Bad Request",
            &json!({ "error": "expected /api/image/<id>/<expected|actual|diff>" }),
        )
        .await?;
        return Ok(());
    };
    if kind.contains('/') || !is_valid_item_id(id) {
        write_json_resp(
            stream,
            "400 Bad Request",
            &json!({ "error": "invalid image route parameters" }),
        )
        .await?;
        return Ok(());
    }

    let target_raw: Option<String> = {
        let st = ctx.state.lock().await;
        let Some(item) = st.manifest.items.iter().find(|i| i.id == id) else {
            drop(st);
            write_json_resp(
                stream,
                "404 Not Found",
                &json!({ "error": format!("diff item not found: {id}") }),
            )
            .await?;
            return Ok(());
        };
        match kind {
            "expected" => Some(item.expected_path.clone()),
            "actual" => Some(item.actual_path.clone()),
            "diff" => item.diff_path.clone(),
            _ => {
                drop(st);
                write_json_resp(
                    stream,
                    "400 Bad Request",
                    &json!({ "error": "image kind must be expected, actual, or diff" }),
                )
                .await?;
                return Ok(());
            }
        }
    };

    let Some(raw_path) = target_raw else {
        write_json_resp(
            stream,
            "404 Not Found",
            &json!({ "error": format!("no {kind} image available for item {id}") }),
        )
        .await?;
        return Ok(());
    };

    let ws = ctx.workspace_canon.clone();
    let rd = ctx.results_dir_canon.clone();
    let val_res = tokio::task::spawn_blocking(move || {
        validate_source_image_path(&[ws.as_path(), rd.as_path()], &raw_path)
    })
    .await
    .map_err(|e| anyhow::anyhow!("image validation worker failed: {e}"))?;
    let validated = match val_res {
        Ok(p) => p,
        Err(PathValidationError::NotFound(msg)) => {
            write_json_resp(stream, "404 Not Found", &json!({ "error": msg })).await?;
            return Ok(());
        }
        Err(PathValidationError::Forbidden(msg)) => {
            write_json_resp(stream, "403 Forbidden", &json!({ "error": msg })).await?;
            return Ok(());
        }
    };

    let Some(mime) = image_mime_type(&validated) else {
        write_json_resp(
            stream,
            "403 Forbidden",
            &json!({ "error": "unsupported image extension" }),
        )
        .await?;
        return Ok(());
    };

    let bytes = match tokio::fs::read(&validated).await {
        Ok(b) => b,
        Err(_) => {
            write_json_resp(
                stream,
                "404 Not Found",
                &json!({ "error": "image file not found" }),
            )
            .await?;
            return Ok(());
        }
    };

    write_http_resp(
        stream,
        "200 OK",
        mime,
        &[
            ("Cache-Control", "no-store"),
            ("Content-Security-Policy", "sandbox"),
        ],
        &bytes,
    )
    .await
}

async fn read_http_request(stream: &mut TcpStream) -> anyhow::Result<ReadReqOutcome> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_double_crlf(&buf) {
            break pos;
        }
        if buf.len() >= MAX_REVIEW_HEADER_BYTES {
            return Ok(ReadReqOutcome::BadRequest("headers too large"));
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(ReadReqOutcome::Eof);
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let head_str = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head_str.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let Some(method) = parts.next().map(ToString::to_string) else {
        return Ok(ReadReqOutcome::BadRequest("missing HTTP method"));
    };
    let Some(target) = parts.next().map(ToString::to_string) else {
        return Ok(ReadReqOutcome::BadRequest("missing HTTP target"));
    };

    let mut headers: HashMap<String, String> = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_len: usize = match headers.get("content-length") {
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) => n,
            Err(_) => return Ok(ReadReqOutcome::BadRequest("invalid content-length")),
        },
        None => 0,
    };
    if content_len > MAX_REVIEW_BODY_BYTES {
        return Ok(ReadReqOutcome::PayloadTooLarge);
    }

    let mut body = buf[header_end + 4..].to_vec();
    if body.len() > content_len {
        body.truncate(content_len);
    }
    while body.len() < content_len {
        let remaining = content_len - body.len();
        let to_read = remaining.min(tmp.len());
        let n = stream.read(&mut tmp[..to_read]).await?;
        if n == 0 {
            return Ok(ReadReqOutcome::BadRequest(
                "unexpected EOF before Content-Length",
            ));
        }
        body.extend_from_slice(&tmp[..n]);
    }

    Ok(ReadReqOutcome::Request {
        method,
        target,
        headers,
        body,
    })
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

pub(crate) fn is_allowed_host_header(
    headers: &HashMap<String, String>,
    bound_host: &str,
    bound_port: u16,
) -> bool {
    let Some(raw_host) = headers.get("host") else {
        return true;
    };
    let host = raw_host.trim().to_ascii_lowercase();
    let stripped_bound = bound_host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    let bound_with_port = if stripped_bound.contains(':') {
        format!("[{stripped_bound}]:{bound_port}")
    } else {
        format!("{stripped_bound}:{bound_port}")
    };
    host == bound_with_port
        || host == stripped_bound
        || host == format!("127.0.0.1:{bound_port}")
        || host == "127.0.0.1"
        || host == format!("localhost:{bound_port}")
        || host == "localhost"
        || host == format!("[::1]:{bound_port}")
        || host == "[::1]"
}

pub(crate) fn is_allowed_post_origin(
    headers: &HashMap<String, String>,
    bound_host: &str,
    bound_port: u16,
) -> bool {
    if let Some(sfs) = headers.get("sec-fetch-site") {
        let sfs_l = sfs.trim().to_ascii_lowercase();
        if sfs_l != "same-origin" && sfs_l != "none" {
            return false;
        }
    }
    if let Some(origin) = headers.get("origin") {
        let origin = origin.trim();
        let bound_origin = format_host_url(bound_host, bound_port);
        let allowed = origin == bound_origin
            || origin == format!("http://127.0.0.1:{bound_port}")
            || origin == format!("http://localhost:{bound_port}")
            || origin == format!("http://[::1]:{bound_port}");
        if !allowed {
            return false;
        }
    }
    true
}

async fn write_http_resp(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> anyhow::Result<()> {
    let mut hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        let _ = write!(hdr, "{k}: {v}\r\n");
    }
    hdr.push_str("\r\n");
    stream.write_all(hdr.as_bytes()).await?;
    stream.write_all(body).await?;
    Ok(())
}

async fn write_json_resp(stream: &mut TcpStream, status: &str, val: &Value) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec(val)?;
    write_http_resp(
        stream,
        status,
        "application/json; charset=utf-8",
        &[("Cache-Control", "no-store")],
        &bytes,
    )
    .await
}

fn format_host_url(host: &str, port: u16) -> String {
    let stripped = host.trim_start_matches('[').trim_end_matches(']');
    if stripped.contains(':') {
        format!("http://[{stripped}]:{port}")
    } else {
        format!("http://{stripped}:{port}")
    }
}

fn browser_open_url(host: &str, port: u16) -> String {
    let stripped = host.trim_start_matches('[').trim_end_matches(']');
    if stripped == "0.0.0.0" || stripped == "::" {
        format!("http://localhost:{port}")
    } else {
        format_host_url(host, port)
    }
}

fn is_headless_or_ci() -> bool {
    let ci = std::env::var("CI")
        .is_ok_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"));
    if ci {
        return true;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let has_display = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
            || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        if !has_display {
            return true;
        }
    }
    false
}

fn open_in_os_browser(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
}

const REVIEW_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>PlayRight — Visual Review</title>
<style>
  :root {
    --bg: #070b14;
    --panel: #0d1322;
    --panel2: #121b2f;
    --stage: #050810;
    --border: #1e293b;
    --border-hi: #334155;
    --text: #f8fafc;
    --muted: #94a3b8;
    --emerald: #10b981;
    --emerald-bg: rgba(16, 185, 129, 0.16);
    --amber: #f59e0b;
    --amber-bg: rgba(245, 158, 11, 0.16);
    --red: #ef4444;
    --red-bg: rgba(239, 68, 68, 0.16);
    --blue: #3b82f6;
    --blue-bg: rgba(59, 130, 246, 0.16);
    --checker-a: #0f172a;
    --checker-b: #1e293b;
  }
  [data-theme="light"] {
    --bg: #f8fafc;
    --panel: #ffffff;
    --panel2: #f1f5f9;
    --stage: #e2e8f0;
    --border: #cbd5e1;
    --border-hi: #94a3b8;
    --text: #0f172a;
    --muted: #475569;
    --emerald: #059669;
    --emerald-bg: rgba(5, 150, 105, 0.14);
    --amber: #d97706;
    --amber-bg: rgba(217, 119, 6, 0.14);
    --red: #dc2626;
    --red-bg: rgba(220, 38, 38, 0.14);
    --blue: #2563eb;
    --blue-bg: rgba(37, 99, 235, 0.14);
    --checker-a: #ffffff;
    --checker-b: #cbd5e1;
  }
  * { box-sizing: border-box; }
  html, body { height: 100%; margin: 0; }
  body {
    background: var(--bg);
    color: var(--text);
    font-family: ui-sans-serif, -apple-system, BlinkMacSystemFont, "Segoe UI", Inter, sans-serif;
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }
  code, pre, .mono { font-family: ui-monospace, "SF Mono", Menlo, Consolas, monospace; }
  header {
    background: var(--panel);
    border-bottom: 1px solid var(--border);
    padding: 10px 16px;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    flex-shrink: 0;
  }
  .brand-group { display: flex; align-items: center; gap: 12px; }
  .brand { font-weight: 800; font-size: 15px; letter-spacing: -0.01em; display: flex; align-items: center; gap: 6px; }
  .brand-accent { color: var(--emerald); }
  .ws-tag {
    font-size: 11.5px;
    color: var(--muted);
    background: var(--panel2);
    border: 1px solid var(--border);
    padding: 2px 8px;
    border-radius: 6px;
  }
  .progress-wrap { display: flex; align-items: center; gap: 10px; }
  .progress-bar {
    width: 140px;
    height: 8px;
    border-radius: 99px;
    background: var(--panel2);
    border: 1px solid var(--border);
    overflow: hidden;
  }
  .progress-fill {
    height: 100%;
    width: 0%;
    background: linear-gradient(90deg, var(--emerald), #34d399);
    transition: width 0.2s ease;
  }
  .progress-text { font-size: 12px; color: var(--muted); font-weight: 600; white-space: nowrap; }
  .counts { display: flex; align-items: center; gap: 6px; font-size: 11.5px; font-weight: 700; }
  .pill-count { padding: 2px 8px; border-radius: 999px; }
  .c-pending { background: var(--amber-bg); color: var(--amber); }
  .c-accepted { background: var(--emerald-bg); color: var(--emerald); }
  .c-rejected { background: var(--red-bg); color: var(--red); }
  .header-controls { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; }
  .filter-pills { display: inline-flex; background: var(--panel2); border: 1px solid var(--border); border-radius: 8px; padding: 2px; gap: 2px; }
  .filter-pill {
    border: none;
    background: transparent;
    color: var(--muted);
    padding: 4px 9px;
    border-radius: 6px;
    font-size: 12px;
    font-weight: 600;
    cursor: pointer;
  }
  .filter-pill.active { background: var(--panel); color: var(--text); box-shadow: 0 1px 2px rgba(0,0,0,0.2); }
  button, input, select {
    font: inherit;
    color: var(--text);
    background: var(--bg);
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 5px 10px;
    font-size: 12.5px;
  }
  button { cursor: pointer; background: var(--panel2); font-weight: 600; transition: border-color 0.12s ease, background 0.12s ease; }
  button:hover:not(:disabled) { border-color: var(--border-hi); }
  button:disabled { opacity: 0.4; cursor: not-allowed; }
  button.btn-accept { background: rgba(16,185,129,0.18); border-color: var(--emerald); color: var(--emerald); }
  button.btn-accept:hover:not(:disabled) { background: rgba(16,185,129,0.28); }
  button.btn-reject { background: rgba(239,68,68,0.16); border-color: var(--red); color: var(--red); }
  button.btn-reject:hover:not(:disabled) { background: rgba(239,68,68,0.26); }
  button.btn-undo { background: rgba(245,158,11,0.14); border-color: var(--amber); color: var(--amber); }
  button.btn-active { background: var(--blue-bg); border-color: var(--blue); color: var(--blue); }
  .layout {
    flex: 1;
    display: grid;
    grid-template-columns: 330px 1fr;
    min-height: 0;
  }
  @media (max-width: 960px) {
    .layout { grid-template-columns: 1fr; grid-template-rows: 240px 1fr; }
  }
  .sidebar {
    background: var(--panel);
    border-right: 1px solid var(--border);
    display: flex;
    flex-direction: column;
    min-height: 0;
  }
  .sidebar-list { flex: 1; overflow-y: auto; padding: 8px; display: flex; flex-direction: column; gap: 4px; }
  .diff-row {
    padding: 9px 10px;
    border-radius: 8px;
    border: 1px solid transparent;
    cursor: pointer;
    display: flex;
    flex-direction: column;
    gap: 4px;
    background: transparent;
  }
  .diff-row:hover { background: var(--panel2); }
  .diff-row.active { background: var(--panel2); border-color: var(--emerald); }
  .diff-row-top { display: flex; align-items: center; gap: 7px; }
  .status-dot { width: 8px; height: 8px; border-radius: 99px; flex-shrink: 0; }
  .dot-pending { background: var(--amber); }
  .dot-accepted { background: var(--emerald); }
  .dot-rejected { background: var(--red); }
  .row-title { font-size: 12.5px; font-weight: 600; flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .row-meta { display: flex; align-items: center; justify-content: space-between; gap: 6px; font-size: 11px; color: var(--muted); padding-left: 15px; }
  .row-file { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; flex: 1; min-width: 0; }
  .row-badges { display: flex; align-items: center; gap: 4px; flex-shrink: 0; }
  .tag {
    font-size: 10px;
    font-weight: 700;
    padding: 1px 6px;
    border-radius: 999px;
    background: var(--bg);
    border: 1px solid var(--border);
    color: var(--muted);
  }
  .tag-new { background: var(--blue-bg); border-color: var(--blue); color: var(--blue); }
  .tag-diff { background: var(--amber-bg); border-color: transparent; color: var(--amber); }
  .main {
    display: flex;
    flex-direction: column;
    min-height: 0;
    min-width: 0;
    background: var(--stage);
  }
  .item-header {
    background: var(--panel);
    border-bottom: 1px solid var(--border);
    padding: 10px 16px;
    display: flex;
    flex-direction: column;
    gap: 6px;
    flex-shrink: 0;
  }
  .item-title-row { display: flex; align-items: center; justify-content: space-between; gap: 10px; flex-wrap: wrap; }
  .item-title { font-size: 14px; font-weight: 700; }
  .item-meta-row { display: flex; align-items: center; gap: 10px; flex-wrap: wrap; font-size: 12px; color: var(--muted); }
  .error-banner {
    font-size: 11.5px;
    color: var(--red);
    background: var(--red-bg);
    border: 1px solid rgba(239,68,68,0.3);
    border-radius: 6px;
    padding: 6px 10px;
    white-space: pre-wrap;
    word-break: break-word;
    max-height: 84px;
    overflow: auto;
  }
  .toolbar {
    background: var(--panel);
    border-bottom: 1px solid var(--border);
    padding: 8px 16px;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    flex-shrink: 0;
  }
  .toolbar-group { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
  .stage-body {
    flex: 1;
    overflow: auto;
    padding: 16px;
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 14px;
    min-height: 0;
  }
  .sbs-grid {
    width: 100%;
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(280px, 1fr));
    gap: 14px;
    align-items: start;
  }
  .img-card {
    background: var(--panel);
    border: 1px solid var(--border);
    border-radius: 10px;
    overflow: hidden;
    display: flex;
    flex-direction: column;
  }
  .img-card-head {
    padding: 8px 12px;
    border-bottom: 1px solid var(--border);
    display: flex;
    align-items: center;
    justify-content: space-between;
    font-size: 11.5px;
    font-weight: 700;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--muted);
  }
  .img-wrap {
    padding: 12px;
    display: flex;
    align-items: center;
    justify-content: center;
    overflow: auto;
    min-height: 180px;
    background: var(--stage);
  }
  .checker {
    background-image:
      linear-gradient(45deg, var(--checker-b) 25%, transparent 25%),
      linear-gradient(-45deg, var(--checker-b) 25%, transparent 25%),
      linear-gradient(45deg, transparent 75%, var(--checker-b) 75%),
      linear-gradient(-45deg, transparent 75%, var(--checker-b) 75%);
    background-size: 16px 16px;
    background-position: 0 0, 0 8px, 8px -8px, -8px 0px;
    background-color: var(--checker-a);
  }
  .img-wrap.zoom-fit img { max-width: 100%; height: auto; display: block; }
  .img-wrap.zoom-100 img { width: auto; max-width: none; height: auto; display: block; }
  .img-wrap.zoom-200 img { max-width: none; display: block; }
  .stage-scroll {
    width: 100%;
    overflow: auto;
    display: flex;
    justify-content: safe center;
  }
  .empty-state {
    padding: 36px 24px;
    text-align: center;
    color: var(--muted);
    font-size: 13px;
  }
  .swipe-stage {
    position: relative;
    display: inline-block;
    border: 1px solid var(--border);
    border-radius: 10px;
    overflow: hidden;
    user-select: none;
    touch-action: none;
    flex-shrink: 0;
  }
  .swipe-stage.zoom-fit { max-width: 100%; }
  .swipe-stage.zoom-100, .swipe-stage.zoom-200 { max-width: none; }
  .swipe-stage > img { display: block; height: auto; pointer-events: none; }
  .swipe-stage.zoom-fit > img { max-width: 100%; }
  .swipe-stage.zoom-100 > img, .swipe-stage.zoom-200 > img { max-width: none; }
  .swipe-actual-layer {
    position: absolute;
    inset: 0;
    pointer-events: none;
  }
  .swipe-actual-layer img { width: 100%; height: 100%; object-fit: contain; object-position: top left; }
  .swipe-divider {
    position: absolute;
    top: 0;
    bottom: 0;
    width: 2px;
    background: var(--emerald);
    cursor: ew-resize;
    transform: translateX(-1px);
  }
  .swipe-handle {
    position: absolute;
    top: 50%;
    left: 50%;
    transform: translate(-50%, -50%);
    width: 30px;
    height: 30px;
    border-radius: 999px;
    background: var(--panel);
    border: 2px solid var(--emerald);
    color: var(--emerald);
    display: flex;
    align-items: center;
    justify-content: center;
    font-size: 12px;
    font-weight: 800;
    box-shadow: 0 2px 10px rgba(0,0,0,0.45);
  }
  .swipe-label {
    position: absolute;
    top: 10px;
    padding: 3px 8px;
    border-radius: 6px;
    font-size: 11px;
    font-weight: 700;
    background: rgba(7, 11, 20, 0.78);
    color: #f8fafc;
    pointer-events: none;
  }
  .swipe-label-left { left: 10px; }
  .swipe-label-right { right: 10px; }
  .onion-controls {
    display: flex;
    align-items: center;
    gap: 10px;
    background: var(--panel);
    border: 1px solid var(--border);
    padding: 8px 14px;
    border-radius: 10px;
    font-size: 12px;
    color: var(--muted);
  }
  .onion-controls input[type="range"] { width: 220px; padding: 0; border: none; background: transparent; }
  .onion-stage {
    position: relative;
    display: inline-block;
    border: 1px solid var(--border);
    border-radius: 10px;
    overflow: hidden;
    flex-shrink: 0;
  }
  .onion-stage.zoom-fit { max-width: 100%; }
  .onion-stage.zoom-100, .onion-stage.zoom-200 { max-width: none; }
  .onion-stage > img { display: block; height: auto; }
  .onion-stage.zoom-fit > img { max-width: 100%; }
  .onion-stage.zoom-100 > img, .onion-stage.zoom-200 > img { max-width: none; }
  .onion-actual { position: absolute; inset: 0; width: 100%; height: 100%; object-fit: contain; object-position: top left; }
  .toast {
    position: fixed;
    bottom: 16px;
    right: 16px;
    background: var(--panel);
    border: 1px solid var(--emerald);
    color: var(--text);
    padding: 9px 14px;
    border-radius: 8px;
    font-size: 12.5px;
    font-weight: 600;
    box-shadow: 0 8px 24px rgba(0,0,0,0.4);
    opacity: 0;
    pointer-events: none;
    transition: opacity 0.18s ease;
    z-index: 50;
  }
  .toast.show { opacity: 1; }
  .toast.err { border-color: var(--red); color: var(--red); }
  .kbd-hint { font-size: 11px; color: var(--muted); }
  .matrix-filter-select { display: none; }
  .matrix-filter-select.visible { display: inline-block; }
  .matrix-bar {
    width: 100%;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    background: var(--panel);
    border: 1px solid var(--border);
    border-radius: 10px;
    padding: 8px 12px;
  }
  .matrix-bar-meta { font-size: 12px; color: var(--muted); }
  .matrix-group {
    width: 100%;
    background: var(--panel);
    border: 1px solid var(--border);
    border-radius: 10px;
    overflow: hidden;
    display: flex;
    flex-direction: column;
  }
  .matrix-group-head {
    padding: 10px 14px;
    border-bottom: 1px solid var(--border);
    background: var(--panel2);
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
  }
  .matrix-group-title-wrap { display: flex; flex-direction: column; gap: 3px; min-width: 0; }
  .matrix-group-title { font-size: 13.5px; font-weight: 700; display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
  .matrix-group-sub { font-size: 11.5px; color: var(--muted); display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
  .matrix-group-actions { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
  .matrix-rows { display: flex; flex-direction: column; gap: 12px; padding: 12px; }
  .matrix-vp-row { display: flex; flex-direction: column; gap: 8px; }
  .matrix-vp-label {
    font-size: 11.5px;
    font-weight: 700;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--muted);
    display: flex;
    align-items: center;
    gap: 6px;
  }
  .matrix-cells-grid {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(240px, 1fr));
    gap: 12px;
    align-items: start;
  }
  .matrix-cell {
    background: var(--bg);
    border: 1px solid var(--border);
    border-radius: 9px;
    overflow: hidden;
    display: flex;
    flex-direction: column;
    cursor: pointer;
    transition: border-color 0.12s ease, box-shadow 0.12s ease;
  }
  .matrix-cell:hover { border-color: var(--border-hi); }
  .matrix-cell.active { border-color: var(--emerald); box-shadow: 0 0 0 1px var(--emerald); }
  .matrix-cell-head {
    padding: 7px 10px;
    border-bottom: 1px solid var(--border);
    background: var(--panel);
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 6px;
    flex-wrap: wrap;
  }
  .matrix-cell-id { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
  .matrix-cell .img-wrap { min-height: 140px; max-height: 360px; padding: 8px; }
  .matrix-cell-foot {
    padding: 6px 10px;
    border-top: 1px solid var(--border);
    background: var(--panel);
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 6px;
    flex-wrap: wrap;
  }
  .matrix-cell-btns { display: flex; align-items: center; gap: 4px; }
  .matrix-cell-btns button { padding: 3px 7px; font-size: 11px; border-radius: 6px; }
  .tag-vp { background: var(--blue-bg); border-color: transparent; color: var(--blue); }
  .tag-theme { background: var(--panel2); border-color: var(--border); color: var(--text); }
  .tag-engine { background: var(--emerald-bg); border-color: transparent; color: var(--emerald); }
</style>
</head>
<body>
<header>
  <div class="brand-group">
    <div class="brand">
      <span>Play<span class="brand-accent">Right</span> Visual Review</span>
    </div>
    <span class="ws-tag mono" id="ws-name">workspace</span>
    <div class="progress-wrap">
      <div class="progress-bar"><div class="progress-fill" id="progress-fill"></div></div>
      <span class="progress-text mono" id="progress-text">0 / 0 reviewed</span>
    </div>
    <div class="counts">
      <span class="pill-count c-pending" id="cnt-pending">0 pending</span>
      <span class="pill-count c-accepted" id="cnt-accepted">0 accepted</span>
      <span class="pill-count c-rejected" id="cnt-rejected">0 rejected</span>
    </div>
  </div>
  <div class="header-controls">
    <div class="filter-pills" id="filter-pills">
      <button class="filter-pill active" data-filter="pending">Pending</button>
      <button class="filter-pill" data-filter="accepted">Accepted</button>
      <button class="filter-pill" data-filter="rejected">Rejected</button>
      <button class="filter-pill" data-filter="all">All</button>
    </div>
    <select id="project-filter" aria-label="Filter by project">
      <option value="">All projects</option>
    </select>
    <select id="viewport-filter" class="matrix-filter-select" aria-label="Filter by viewport">
      <option value="">All viewports</option>
    </select>
    <select id="theme-filter" class="matrix-filter-select" aria-label="Filter by theme">
      <option value="">All themes</option>
    </select>
    <select id="engine-filter" class="matrix-filter-select" aria-label="Filter by engine">
      <option value="">All engines</option>
    </select>
    <input id="search-input" type="search" placeholder="Search test or file..." aria-label="Search diffs" />
    <button class="btn-accept" id="btn-accept-all">Accept All Pending</button>
    <button id="btn-theme" title="Toggle dark/light theme">Light</button>
  </div>
</header>

<div class="layout">
  <aside class="sidebar">
    <div class="sidebar-list" id="sidebar-list"></div>
  </aside>
  <main class="main">
    <div class="item-header" id="item-header"></div>
    <div class="toolbar">
      <div class="toolbar-group" id="mode-buttons">
        <button data-mode="sbs" class="btn-active">[1] Side-by-Side</button>
        <button data-mode="swipe">[2] Swipe</button>
        <button data-mode="onion">[3] Onion Skin</button>
        <button data-mode="diff">[4] Diff</button>
        <button data-mode="matrix" id="btn-mode-matrix" style="display:none">[5] Matrix Grid</button>
      </div>
      <div class="toolbar-group">
        <button id="btn-checker">[C] Checker</button>
        <button data-zoom="fit" class="btn-active">Fit</button>
        <button data-zoom="100">100%</button>
        <button data-zoom="200">200%</button>
      </div>
      <div class="toolbar-group">
        <button class="btn-accept" id="btn-accept">[A] Accept</button>
        <button class="btn-reject" id="btn-reject">[R] Reject</button>
        <button class="btn-undo" id="btn-undo">[U] Undo</button>
      </div>
    </div>
    <div class="stage-body" id="stage-body"></div>
  </main>
</div>
<div class="toast" id="toast"></div>

<script>
const state = {
  items: [],
  counts: { total: 0, pending: 0, accepted: 0, rejected: 0 },
  projects: [],
  matrix: null,
  matrixGroups: [],
  workspaceRoot: '',
  workspaceName: '',
  filter: 'pending',
  project: '',
  viewport: '',
  theme: '',
  engine: '',
  search: '',
  selectedId: null,
  mode: 'sbs',
  matrixPreview: 'actual',
  initializedMode: false,
  zoom: 'fit',
  checker: false,
  swipePct: 50,
  onionOpacity: 50,
  rev: 1,
  busy: false,
};

function el(tag, attrs, text) {
  const node = document.createElement(tag);
  if (attrs) {
    for (const [k, v] of Object.entries(attrs)) {
      if (k === 'className') node.className = v;
      else if (k === 'dataset') {
        for (const [dk, dv] of Object.entries(v)) node.dataset[dk] = dv;
      } else if (v !== undefined && v !== null) {
        node.setAttribute(k, String(v));
      }
    }
  }
  if (text !== undefined && text !== null) node.textContent = String(text);
  return node;
}

let toastTimer = null;
function showToast(msg, isErr) {
  const t = document.getElementById('toast');
  t.textContent = msg;
  t.className = 'toast show' + (isErr ? ' err' : '');
  if (toastTimer) clearTimeout(toastTimer);
  toastTimer = setTimeout(() => {
    t.className = 'toast';
  }, 2400);
}

function shortPath(p) {
  if (!p) return '';
  const root = state.workspaceRoot;
  if (root && p.startsWith(root)) {
    const trimmed = p.slice(root.length).replace(/^[/\\]/, '');
    return trimmed || p;
  }
  return p;
}

function fmtSize(sz) {
  if (!Array.isArray(sz) || sz.length !== 2) return '';
  return sz[0] + 'x' + sz[1];
}

function fmtRatio(ratio) {
  if (typeof ratio !== 'number' || Number.isNaN(ratio)) return '';
  return (ratio * 100).toFixed(2) + '%';
}

function imgUrl(id, kind) {
  return '/api/image/' + encodeURIComponent(id) + '/' + kind + '?v=' + state.rev;
}

function matchesDimensionFilters(item) {
  if (state.project && item.project !== state.project) return false;
  if (state.viewport && (!item.matrix || item.matrix.viewport !== state.viewport)) return false;
  if (state.theme && (!item.matrix || item.matrix.theme !== state.theme)) return false;
  if (state.engine && (!item.matrix || item.matrix.engine !== state.engine)) return false;
  return true;
}

function filteredItems() {
  const q = state.search.trim().toLowerCase();
  return state.items.filter((item) => {
    if (state.filter !== 'all' && item.status !== state.filter) return false;
    if (!matchesDimensionFilters(item)) return false;
    if (q) {
      const m = item.matrix;
      const hay = (
        item.test_title +
        ' ' +
        item.file +
        ' ' +
        item.project +
        ' ' +
        (item.snapshot_name || '') +
        (m ? ' ' + m.viewport + ' ' + m.theme + ' ' + m.engine + ' ' + (m.base_project || '') : '')
      ).toLowerCase();
      if (!hay.includes(q)) return false;
    }
    return true;
  });
}

function currentItem() {
  const list = filteredItems();
  if (!list.length) return null;
  const found = list.find((i) => i.id === state.selectedId);
  if (found) return found;
  state.selectedId = list[0].id;
  return list[0];
}

function applyPayload(data) {
  state.items = Array.isArray(data.items) ? data.items : [];
  state.counts = data.counts || { total: state.items.length, pending: 0, accepted: 0, rejected: 0 };
  state.projects = Array.isArray(data.projects) ? data.projects : [];
  state.matrix = data.matrix || null;
  state.matrixGroups = Array.isArray(data.matrix_groups) ? data.matrix_groups : [];
  state.workspaceRoot = data.workspace_root || '';
  state.workspaceName = data.workspace_name || 'workspace';
  state.rev += 1;

  if (!state.initializedMode) {
    state.initializedMode = true;
    if (state.matrix && state.matrixGroups.length > 0) {
      state.mode = 'matrix';
    }
  } else if (!state.matrix && state.mode === 'matrix') {
    state.mode = 'sbs';
  }

  // If filter is 'pending' and nothing is pending anymore, switch to 'all' so user sees reviewed items.
  if (state.filter === 'pending' && state.counts.pending === 0 && state.counts.total > 0) {
    state.filter = 'all';
  }
  renderAll();
}

async function fetchState() {
  try {
    const res = await fetch('/api/state', { cache: 'no-store' });
    const data = await res.json();
    if (!res.ok) throw new Error(data.error || 'failed to load state');
    applyPayload(data);
  } catch (err) {
    showToast(String(err.message || err), true);
  }
}

async function postAction(endpoint, body, successMsg, advanceAfter) {
  if (state.busy) return;
  const prevList = filteredItems();
  const prevIdx = prevList.findIndex((i) => i.id === state.selectedId);
  const nextCandidate =
    advanceAfter && prevIdx >= 0
      ? (prevList[prevIdx + 1] || prevList[prevIdx - 1] || null)
      : null;

  state.busy = true;
  renderToolbarButtons();
  try {
    const res = await fetch(endpoint, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body || {}),
    });
    const data = await res.json();
    if (!res.ok) throw new Error(data.error || 'request failed');
    if (nextCandidate) {
      state.selectedId = nextCandidate.id;
    }
    applyPayload(data);
    if (typeof successMsg === 'function') {
      const outcome = successMsg(data);
      if (outcome && outcome.text) showToast(outcome.text, !!outcome.isErr);
    } else if (successMsg) {
      showToast(successMsg, false);
    }
  } catch (err) {
    showToast(String(err.message || err), true);
  } finally {
    state.busy = false;
    renderToolbarButtons();
  }
}

function renderHeader() {
  document.getElementById('ws-name').textContent = state.workspaceName;
  const reviewed = (state.counts.accepted || 0) + (state.counts.rejected || 0);
  const total = state.counts.total || 0;
  const pct = total > 0 ? Math.round((reviewed / total) * 100) : 100;
  document.getElementById('progress-fill').style.width = pct + '%';
  document.getElementById('progress-text').textContent = reviewed + ' / ' + total + ' reviewed';
  document.getElementById('cnt-pending').textContent = (state.counts.pending || 0) + ' pending';
  document.getElementById('cnt-accepted').textContent = (state.counts.accepted || 0) + ' accepted';
  document.getElementById('cnt-rejected').textContent = (state.counts.rejected || 0) + ' rejected';

  const pills = document.querySelectorAll('#filter-pills .filter-pill');
  for (const p of pills) {
    p.classList.toggle('active', p.dataset.filter === state.filter);
  }

  const sel = document.getElementById('project-filter');
  const prevVal = state.project;
  sel.replaceChildren(el('option', { value: '' }, 'All projects'));
  for (const proj of state.projects) {
    sel.appendChild(el('option', { value: proj }, proj));
  }
  sel.value = state.projects.includes(prevVal) ? prevVal : '';

  function syncMatrixSelect(id, allLabel, values, curKey) {
    const node = document.getElementById(id);
    const hasValues = state.matrix && Array.isArray(values) && values.length > 0;
    node.classList.toggle('visible', !!hasValues);
    if (!hasValues) {
      state[curKey] = '';
      return;
    }
    const prev = state[curKey];
    node.replaceChildren(el('option', { value: '' }, allLabel));
    for (const v of values) {
      node.appendChild(el('option', { value: v }, v));
    }
    if (values.includes(prev)) {
      node.value = prev;
    } else {
      state[curKey] = '';
      node.value = '';
    }
  }
  syncMatrixSelect('viewport-filter', 'All viewports', state.matrix && state.matrix.viewports, 'viewport');
  syncMatrixSelect('theme-filter', 'All themes', state.matrix && state.matrix.themes, 'theme');
  syncMatrixSelect('engine-filter', 'All engines', state.matrix && state.matrix.engines, 'engine');

  const btnAll = document.getElementById('btn-accept-all');
  const pendingCount = state.items.filter(
    (i) => i.status === 'pending' && matchesDimensionFilters(i)
  ).length;
  btnAll.disabled = state.busy || pendingCount === 0;
  btnAll.textContent = 'Accept All Pending (' + pendingCount + ')';
}

function renderSidebar() {
  const container = document.getElementById('sidebar-list');
  const list = filteredItems();
  container.replaceChildren();
  if (!list.length) {
    container.appendChild(el('div', { className: 'empty-state' }, 'No visual diffs match this filter.'));
    return;
  }
  const active = currentItem();
  for (const item of list) {
    const row = el('div', {
      className: 'diff-row' + (active && active.id === item.id ? ' active' : ''),
      dataset: { id: item.id },
    });
    const top = el('div', { className: 'diff-row-top' });
    top.appendChild(el('span', { className: 'status-dot dot-' + item.status }));
    top.appendChild(el('span', { className: 'row-title', title: item.test_title }, item.test_title));
    row.appendChild(top);

    const meta = el('div', { className: 'row-meta' });
    const loc = shortPath(item.file) + (item.line ? ':' + item.line : '');
    meta.appendChild(el('span', { className: 'row-file mono', title: loc }, loc));

    const badges = el('span', { className: 'row-badges' });
    if (item.matrix) {
      badges.appendChild(el('span', { className: 'tag tag-vp' }, item.matrix.viewport));
      badges.appendChild(el('span', { className: 'tag tag-theme' }, item.matrix.theme));
      badges.appendChild(el('span', { className: 'tag tag-engine' }, item.matrix.engine));
    } else if (item.project) {
      badges.appendChild(el('span', { className: 'tag' }, item.project));
    }
    if (item.is_new_baseline) {
      badges.appendChild(el('span', { className: 'tag tag-new' }, 'NEW'));
    } else if (typeof item.diff_ratio === 'number') {
      badges.appendChild(el('span', { className: 'tag tag-diff mono' }, fmtRatio(item.diff_ratio)));
    }
    meta.appendChild(badges);
    row.appendChild(meta);

    row.addEventListener('click', () => {
      state.selectedId = item.id;
      renderSidebar();
      renderStage();
    });
    container.appendChild(row);
  }
}

function renderToolbarButtons() {
  const item = currentItem();
  const matrixBtn = document.getElementById('btn-mode-matrix');
  if (matrixBtn) {
    matrixBtn.style.display = state.matrix ? '' : 'none';
  }
  for (const btn of document.querySelectorAll('#mode-buttons button')) {
    btn.classList.toggle('btn-active', btn.dataset.mode === state.mode);
  }
  for (const btn of document.querySelectorAll('button[data-zoom]')) {
    btn.classList.toggle('btn-active', btn.dataset.zoom === state.zoom);
  }
  document.getElementById('btn-checker').classList.toggle('btn-active', state.checker);

  document.getElementById('btn-accept').disabled =
    state.busy || !item || item.status === 'accepted';
  document.getElementById('btn-reject').disabled =
    state.busy || !item || item.status === 'rejected' || item.status === 'accepted';
  document.getElementById('btn-undo').disabled =
    state.busy || !item || item.status === 'pending';
}

function renderItemHeader(item) {
  const header = document.getElementById('item-header');
  header.replaceChildren();
  if (!item) {
    header.appendChild(el('div', { className: 'item-title' }, 'No visual diff selected'));
    return;
  }
  const titleRow = el('div', { className: 'item-title-row' });
  titleRow.appendChild(el('div', { className: 'item-title' }, item.test_title));
  const statusTag = el(
    'span',
    { className: 'pill-count c-' + item.status },
    item.status.toUpperCase()
  );
  titleRow.appendChild(statusTag);
  header.appendChild(titleRow);

  const meta = el('div', { className: 'item-meta-row mono' });
  meta.appendChild(el('span', null, shortPath(item.file) + (item.line ? ':' + item.line : '')));
  if (item.matrix) {
    meta.appendChild(
      el('span', { className: 'tag tag-vp' }, item.matrix.viewport + ' (' + item.matrix.width + 'x' + item.matrix.height + ')')
    );
    meta.appendChild(el('span', { className: 'tag tag-theme' }, item.matrix.theme));
    meta.appendChild(el('span', { className: 'tag tag-engine' }, item.matrix.engine));
    if (item.matrix.base_project) {
      meta.appendChild(el('span', { className: 'tag' }, item.matrix.base_project));
    }
  } else if (item.project) {
    meta.appendChild(el('span', { className: 'tag' }, item.project));
  }
  if (item.snapshot_name) {
    meta.appendChild(el('span', { className: 'tag' }, item.snapshot_name));
  }
  if (item.expected_size) meta.appendChild(el('span', null, 'Expected: ' + fmtSize(item.expected_size)));
  if (item.actual_size) meta.appendChild(el('span', null, 'Actual: ' + fmtSize(item.actual_size)));
  if (typeof item.diff_pixels === 'number') {
    meta.appendChild(
      el('span', null, 'Diff: ' + item.diff_pixels.toLocaleString() + ' px (' + fmtRatio(item.diff_ratio) + ')')
    );
  } else if (item.is_new_baseline) {
    meta.appendChild(el('span', { className: 'tag tag-new' }, 'NEW BASELINE'));
  }
  header.appendChild(meta);

  if (item.error_message) {
    header.appendChild(el('div', { className: 'error-banner mono' }, item.error_message));
  }
}

function applyZoom200(img) {
  if (state.zoom !== '200') return;
  function sizeUp() {
    if (img.naturalWidth > 0 && img.naturalHeight > 0) {
      img.style.width = (img.naturalWidth * 2) + 'px';
      img.style.height = (img.naturalHeight * 2) + 'px';
    }
  }
  if (img.complete) sizeUp();
  else img.addEventListener('load', sizeUp, { once: true });
}

function makeImgCard(title, sub, src, missingText) {
  const card = el('div', { className: 'img-card' });
  const head = el('div', { className: 'img-card-head' });
  head.appendChild(el('span', null, title));
  if (sub) head.appendChild(el('span', { className: 'mono' }, sub));
  card.appendChild(head);

  const wrap = el('div', {
    className: 'img-wrap zoom-' + state.zoom + (state.checker ? ' checker' : ''),
  });
  if (!src) {
    wrap.appendChild(el('div', { className: 'empty-state' }, missingText));
  } else {
    const img = el('img', { src, alt: title });
    applyZoom200(img);
    img.addEventListener('error', () => {
      wrap.replaceChildren(el('div', { className: 'empty-state' }, missingText));
    });
    wrap.appendChild(img);
  }
  card.appendChild(wrap);
  return card;
}

function renderSideBySide(stage, item) {
  const grid = el('div', { className: 'sbs-grid' });
  const expSrc =
    item.is_new_baseline && item.status !== 'accepted' ? null : imgUrl(item.id, 'expected');
  grid.appendChild(
    makeImgCard(
      'Expected (Baseline)',
      fmtSize(item.expected_size),
      expSrc,
      'New baseline — no previous snapshot exists.'
    )
  );
  grid.appendChild(
    makeImgCard(
      'Actual (Captured)',
      fmtSize(item.actual_size),
      imgUrl(item.id, 'actual'),
      'Actual screenshot not available.'
    )
  );
  grid.appendChild(
    makeImgCard(
      'Diff',
      typeof item.diff_ratio === 'number' ? fmtRatio(item.diff_ratio) : '',
      item.diff_path ? imgUrl(item.id, 'diff') : null,
      'No diff image generated for this item.'
    )
  );
  stage.appendChild(grid);
}

function renderSwipe(stage, item) {
  if (item.is_new_baseline && item.status !== 'accepted') {
    stage.appendChild(
      el('div', { className: 'empty-state' }, 'Swipe mode requires an existing baseline. Showing Actual below.')
    );
    stage.appendChild(
      makeImgCard('Actual (Captured)', fmtSize(item.actual_size), imgUrl(item.id, 'actual'), 'Actual not found.')
    );
    return;
  }

  const scrollBox = el('div', { className: 'stage-scroll' });
  const wrap = el('div', {
    className: 'swipe-stage zoom-' + state.zoom + (state.checker ? ' checker' : ''),
  });
  const expImg = el('img', { src: imgUrl(item.id, 'expected'), alt: 'Expected' });
  applyZoom200(expImg);
  const actualLayer = el('div', { className: 'swipe-actual-layer' });
  const actImg = el('img', { src: imgUrl(item.id, 'actual'), alt: 'Actual' });
  actualLayer.appendChild(actImg);

  const divider = el('div', { className: 'swipe-divider' });
  const handle = el('div', { className: 'swipe-handle' }, '<>');
  divider.appendChild(handle);

  const lblLeft = el('div', { className: 'swipe-label swipe-label-left' }, 'Expected');
  const lblRight = el('div', { className: 'swipe-label swipe-label-right' }, 'Actual');

  function updateSwipe(pct) {
    const clamped = Math.max(0, Math.min(100, pct));
    state.swipePct = clamped;
    actualLayer.style.clipPath = 'inset(0 0 0 ' + clamped + '%)';
    divider.style.left = clamped + '%';
  }
  updateSwipe(state.swipePct);

  let dragging = false;
  function setFromClientX(clientX) {
    const rect = wrap.getBoundingClientRect();
    if (rect.width <= 0) return;
    updateSwipe(((clientX - rect.left) / rect.width) * 100);
  }
  function stopDrag(ev) {
    dragging = false;
    if (ev && ev.pointerId !== undefined && wrap.hasPointerCapture(ev.pointerId)) {
      try { wrap.releasePointerCapture(ev.pointerId); } catch (_) {}
    }
  }
  wrap.addEventListener('pointerdown', (ev) => {
    dragging = true;
    wrap.setPointerCapture(ev.pointerId);
    setFromClientX(ev.clientX);
  });
  wrap.addEventListener('pointermove', (ev) => {
    if (dragging) setFromClientX(ev.clientX);
  });
  wrap.addEventListener('pointerup', stopDrag);
  wrap.addEventListener('pointercancel', stopDrag);
  wrap.addEventListener('lostpointercapture', () => { dragging = false; });

  wrap.appendChild(expImg);
  wrap.appendChild(actualLayer);
  wrap.appendChild(lblLeft);
  wrap.appendChild(lblRight);
  wrap.appendChild(divider);
  scrollBox.appendChild(wrap);
  stage.appendChild(scrollBox);
}

function renderOnion(stage, item) {
  if (item.is_new_baseline && item.status !== 'accepted') {
    stage.appendChild(
      el('div', { className: 'empty-state' }, 'Onion Skin mode requires an existing baseline. Showing Actual below.')
    );
    stage.appendChild(
      makeImgCard('Actual (Captured)', fmtSize(item.actual_size), imgUrl(item.id, 'actual'), 'Actual not found.')
    );
    return;
  }

  const controls = el('div', { className: 'onion-controls' });
  controls.appendChild(el('span', null, 'Expected'));
  const slider = el('input', {
    type: 'range',
    min: '0',
    max: '100',
    value: String(state.onionOpacity),
    'aria-label': 'Actual image opacity',
  });
  const readout = el('span', { className: 'mono' }, state.onionOpacity + '%');
  controls.appendChild(slider);
  controls.appendChild(el('span', null, 'Actual'));
  controls.appendChild(readout);

  const scrollBox = el('div', { className: 'stage-scroll' });
  const box = el('div', {
    className: 'onion-stage zoom-' + state.zoom + (state.checker ? ' checker' : ''),
  });
  const expImg = el('img', { src: imgUrl(item.id, 'expected'), alt: 'Expected' });
  applyZoom200(expImg);
  const actImg = el('img', { src: imgUrl(item.id, 'actual'), alt: 'Actual', className: 'onion-actual' });
  actImg.style.opacity = String(state.onionOpacity / 100);

  slider.addEventListener('input', () => {
    state.onionOpacity = Number(slider.value);
    actImg.style.opacity = String(state.onionOpacity / 100);
    readout.textContent = state.onionOpacity + '%';
  });

  box.appendChild(expImg);
  box.appendChild(actImg);
  stage.appendChild(controls);
  scrollBox.appendChild(box);
  stage.appendChild(scrollBox);
}

function renderDiffOnly(stage, item) {
  stage.appendChild(
    makeImgCard(
      'Pixel Diff',
      typeof item.diff_pixels === 'number'
        ? item.diff_pixels.toLocaleString() + ' px (' + fmtRatio(item.diff_ratio) + ')'
        : '',
      item.diff_path ? imgUrl(item.id, 'diff') : null,
      'No diff image generated for this snapshot.'
    )
  );
}

function matrixCellImage(cell) {
  if (state.matrixPreview === 'expected') {
    if (cell.is_new_baseline && cell.status !== 'accepted') {
      return { src: null, missing: 'New baseline — no previous snapshot.' };
    }
    return { src: imgUrl(cell.id, 'expected'), missing: 'Expected snapshot not found.' };
  }
  if (state.matrixPreview === 'diff') {
    return {
      src: cell.diff_path ? imgUrl(cell.id, 'diff') : null,
      missing: 'No diff image generated.',
    };
  }
  return { src: imgUrl(cell.id, 'actual'), missing: 'Actual screenshot not available.' };
}

function renderMatrixGrid(stage, activeItem) {
  const visible = filteredItems();
  const byId = new Map();
  for (const it of visible) byId.set(it.id, it);

  const groupsToShow = [];
  const usedIds = new Set();
  for (const g of state.matrixGroups) {
    const cells = [];
    for (const id of g.item_ids || []) {
      const it = byId.get(id);
      if (it) {
        cells.push(it);
        usedIds.add(id);
      }
    }
    if (cells.length > 0) {
      groupsToShow.push({ meta: g, cells });
    }
  }
  const leftovers = visible.filter((it) => !usedIds.has(it.id));
  if (leftovers.length > 0) {
    groupsToShow.push({
      meta: {
        test_title: leftovers[0].test_title,
        file: leftovers[0].file,
        line: leftovers[0].line,
        snapshot_name: leftovers[0].snapshot_name || null,
        base_project: null,
      },
      cells: leftovers,
    });
  }

  const bar = el('div', { className: 'matrix-bar' });
  const previewPills = el('div', { className: 'filter-pills' });
  for (const [key, label] of [
    ['actual', 'Actual'],
    ['diff', 'Diff'],
    ['expected', 'Expected'],
  ]) {
    const btn = el(
      'button',
      { className: 'filter-pill' + (state.matrixPreview === key ? ' active' : '') },
      label
    );
    btn.addEventListener('click', () => {
      state.matrixPreview = key;
      renderStage();
    });
    previewPills.appendChild(btn);
  }
  bar.appendChild(previewPills);
  bar.appendChild(
    el(
      'div',
      { className: 'matrix-bar-meta mono' },
      groupsToShow.length +
        ' snapshot group(s) · ' +
        visible.length +
        ' cell(s) · click cell to select, double-click to inspect'
    )
  );
  stage.appendChild(bar);

  const vpOrder = (state.matrix && state.matrix.viewports) || [];
  const thOrder = (state.matrix && state.matrix.themes) || [];
  const enOrder = (state.matrix && state.matrix.engines) || [];

  function orderIdx(arr, val) {
    const idx = arr.indexOf(val);
    return idx >= 0 ? idx : arr.length + 1;
  }

  for (const grp of groupsToShow) {
    const card = el('section', { className: 'matrix-group' });
    const head = el('div', { className: 'matrix-group-head' });

    const titleWrap = el('div', { className: 'matrix-group-title-wrap' });
    const titleRow = el('div', { className: 'matrix-group-title' });
    titleRow.appendChild(el('span', null, grp.meta.test_title));
    if (grp.meta.snapshot_name) {
      titleRow.appendChild(el('span', { className: 'tag mono' }, grp.meta.snapshot_name));
    }
    if (grp.meta.base_project) {
      titleRow.appendChild(el('span', { className: 'tag' }, grp.meta.base_project));
    }
    titleWrap.appendChild(titleRow);

    const subRow = el('div', { className: 'matrix-group-sub mono' });
    subRow.appendChild(
      el('span', null, shortPath(grp.meta.file) + (grp.meta.line ? ':' + grp.meta.line : ''))
    );
    titleWrap.appendChild(subRow);
    head.appendChild(titleWrap);

    const pendingIds = grp.cells.filter((c) => c.status === 'pending').map((c) => c.id);
    const accCount = grp.cells.filter((c) => c.status === 'accepted').length;
    const rejCount = grp.cells.filter((c) => c.status === 'rejected').length;

    const actions = el('div', { className: 'matrix-group-actions' });
    const counts = el('div', { className: 'counts' });
    counts.appendChild(el('span', { className: 'pill-count c-pending' }, pendingIds.length + ' pending'));
    counts.appendChild(el('span', { className: 'pill-count c-accepted' }, accCount + ' accepted'));
    counts.appendChild(el('span', { className: 'pill-count c-rejected' }, rejCount + ' rejected'));
    actions.appendChild(counts);

    const btnAcceptGrp = el(
      'button',
      { className: 'btn-accept' },
      'Accept Group (' + pendingIds.length + ')'
    );
    btnAcceptGrp.disabled = state.busy || pendingIds.length === 0;
    btnAcceptGrp.addEventListener('click', () => {
      if (!pendingIds.length) return;
      if (
        !window.confirm(
          'Accept all ' +
            pendingIds.length +
            ' pending cell(s) in "' +
            grp.meta.test_title +
            '"? Backups will be saved so each can still be undone.'
        )
      ) {
        return;
      }
      postAction(
        '/api/accept-all',
        { ids: pendingIds },
        (data) => {
          const count = typeof data.accepted_count === 'number' ? data.accepted_count : 0;
          const errs = Array.isArray(data.errors) ? data.errors : [];
          if (errs.length > 0) {
            return {
              text: 'Accepted ' + count + ' cell(s), ' + errs.length + ' failed: ' + errs[0],
              isErr: true,
            };
          }
          return { text: 'Accepted ' + count + ' matrix cell(s)', isErr: false };
        },
        false
      );
    });
    actions.appendChild(btnAcceptGrp);
    head.appendChild(actions);
    card.appendChild(head);

    // Group cells into viewport rows, sorted by theme x engine inside each row.
    const rowMap = new Map();
    for (const cell of grp.cells) {
      const vpKey = cell.matrix ? cell.matrix.viewport : 'default';
      if (!rowMap.has(vpKey)) rowMap.set(vpKey, []);
      rowMap.get(vpKey).push(cell);
    }
    const vpKeys = Array.from(rowMap.keys()).sort((a, b) => {
      const ia = orderIdx(vpOrder, a);
      const ib = orderIdx(vpOrder, b);
      return ia !== ib ? ia - ib : a.localeCompare(b);
    });

    const rowsWrap = el('div', { className: 'matrix-rows' });
    for (const vpKey of vpKeys) {
      const rowCells = rowMap.get(vpKey);
      rowCells.sort((a, b) => {
        const am = a.matrix;
        const bm = b.matrix;
        if (am && bm) {
          const ta = orderIdx(thOrder, am.theme);
          const tb = orderIdx(thOrder, bm.theme);
          if (ta !== tb) return ta - tb;
          const ea = orderIdx(enOrder, am.engine);
          const eb = orderIdx(enOrder, bm.engine);
          if (ea !== eb) return ea - eb;
        }
        return a.project.localeCompare(b.project);
      });

      const vpRow = el('div', { className: 'matrix-vp-row' });
      const firstM = rowCells[0] && rowCells[0].matrix;
      const vpTitle = firstM
        ? vpKey + ' (' + firstM.width + 'x' + firstM.height + ')'
        : vpKey;
      vpRow.appendChild(el('div', { className: 'matrix-vp-label mono' }, vpTitle));

      const grid = el('div', { className: 'matrix-cells-grid' });
      for (const cell of rowCells) {
        const isActive = activeItem && activeItem.id === cell.id;
        const cellEl = el('div', {
          className: 'matrix-cell' + (isActive ? ' active' : ''),
          dataset: { id: cell.id },
        });

        const cellHead = el('div', { className: 'matrix-cell-head' });
        const cellId = el('div', { className: 'matrix-cell-id' });
        cellId.appendChild(el('span', { className: 'status-dot dot-' + cell.status }));
        if (cell.matrix) {
          cellId.appendChild(el('span', { className: 'tag tag-theme' }, cell.matrix.theme));
          cellId.appendChild(el('span', { className: 'tag tag-engine' }, cell.matrix.engine));
        } else if (cell.project) {
          cellId.appendChild(el('span', { className: 'tag' }, cell.project));
        }
        cellHead.appendChild(cellId);

        if (cell.is_new_baseline) {
          cellHead.appendChild(el('span', { className: 'tag tag-new' }, 'NEW'));
        } else if (typeof cell.diff_ratio === 'number') {
          cellHead.appendChild(el('span', { className: 'tag tag-diff mono' }, fmtRatio(cell.diff_ratio)));
        }
        cellEl.appendChild(cellHead);

        const wrap = el('div', {
          className: 'img-wrap zoom-' + state.zoom + (state.checker ? ' checker' : ''),
        });
        const preview = matrixCellImage(cell);
        if (!preview.src) {
          wrap.appendChild(el('div', { className: 'empty-state' }, preview.missing));
        } else {
          const img = el('img', {
            src: preview.src,
            alt: cell.test_title + ' ' + cell.project,
          });
          applyZoom200(img);
          img.addEventListener('error', () => {
            wrap.replaceChildren(el('div', { className: 'empty-state' }, preview.missing));
          });
          wrap.appendChild(img);
        }
        cellEl.appendChild(wrap);

        const foot = el('div', { className: 'matrix-cell-foot' });
        foot.appendChild(
          el('span', { className: 'pill-count c-' + cell.status }, cell.status.toUpperCase())
        );

        const btns = el('div', { className: 'matrix-cell-btns' });
        const bAcc = el('button', { className: 'btn-accept', title: 'Accept cell [A]' }, 'Accept');
        bAcc.disabled = state.busy || cell.status === 'accepted';
        bAcc.addEventListener('click', (ev) => {
          ev.stopPropagation();
          state.selectedId = cell.id;
          postAction('/api/accept', { id: cell.id }, acceptToastFor(cell), true);
        });
        const bRej = el('button', { className: 'btn-reject', title: 'Reject cell [R]' }, 'Reject');
        bRej.disabled = state.busy || cell.status !== 'pending';
        bRej.addEventListener('click', (ev) => {
          ev.stopPropagation();
          state.selectedId = cell.id;
          postAction('/api/reject', { id: cell.id }, 'Marked as rejected', true);
        });
        const bUndo = el('button', { className: 'btn-undo', title: 'Undo cell [U]' }, 'Undo');
        bUndo.disabled = state.busy || cell.status === 'pending';
        bUndo.addEventListener('click', (ev) => {
          ev.stopPropagation();
          state.selectedId = cell.id;
          postAction('/api/undo', { id: cell.id }, 'Undid review decision', false);
        });
        const bInspect = el('button', { title: 'Inspect Side-by-Side [1]' }, 'Inspect');
        bInspect.addEventListener('click', (ev) => {
          ev.stopPropagation();
          state.selectedId = cell.id;
          state.mode = 'sbs';
          renderSidebar();
          renderStage();
        });

        btns.appendChild(bAcc);
        btns.appendChild(bRej);
        btns.appendChild(bUndo);
        btns.appendChild(bInspect);
        foot.appendChild(btns);
        cellEl.appendChild(foot);

        cellEl.addEventListener('click', () => {
          state.selectedId = cell.id;
          renderSidebar();
          renderStage();
        });
        cellEl.addEventListener('dblclick', () => {
          state.selectedId = cell.id;
          state.mode = 'sbs';
          renderSidebar();
          renderStage();
        });

        grid.appendChild(cellEl);
      }
      vpRow.appendChild(grid);
      rowsWrap.appendChild(vpRow);
    }
    card.appendChild(rowsWrap);
    stage.appendChild(card);
  }
}

function renderStage() {
  const item = currentItem();
  renderItemHeader(item);
  renderToolbarButtons();
  const stage = document.getElementById('stage-body');
  stage.replaceChildren();
  if (!item) {
    stage.appendChild(
      el('div', { className: 'empty-state' }, 'All caught up! Select another filter to inspect reviewed baselines.')
    );
    return;
  }
  if (state.mode === 'sbs') renderSideBySide(stage, item);
  else if (state.mode === 'swipe') renderSwipe(stage, item);
  else if (state.mode === 'onion') renderOnion(stage, item);
  else if (state.mode === 'diff') renderDiffOnly(stage, item);
  else if (state.mode === 'matrix') renderMatrixGrid(stage, item);

  const modeHint = state.matrix ? '[1-5] Mode' : '[1-4] Mode';
  stage.appendChild(
    el(
      'div',
      { className: 'kbd-hint mono' },
      'Shortcuts: [A] Accept  [R] Reject  [U] Undo  [J/K] Next/Prev  ' + modeHint + '  [C] Checker'
    )
  );
}

function renderAll() {
  renderHeader();
  renderSidebar();
  renderStage();
}

function moveSelection(delta) {
  const list = filteredItems();
  if (!list.length) return;
  const idx = list.findIndex((i) => i.id === state.selectedId);
  const next = idx < 0 ? 0 : Math.max(0, Math.min(list.length - 1, idx + delta));
  state.selectedId = list[next].id;
  renderSidebar();
  renderStage();
  const activeEl = document.querySelector('.diff-row.active');
  if (activeEl) activeEl.scrollIntoView({ block: 'nearest' });
  const activeCell = document.querySelector('.matrix-cell.active');
  if (activeCell) activeCell.scrollIntoView({ block: 'nearest' });
}

document.querySelectorAll('#filter-pills .filter-pill').forEach((btn) => {
  btn.addEventListener('click', () => {
    state.filter = btn.dataset.filter;
    renderAll();
  });
});

document.getElementById('project-filter').addEventListener('change', (ev) => {
  state.project = ev.target.value;
  renderAll();
});

document.getElementById('viewport-filter').addEventListener('change', (ev) => {
  state.viewport = ev.target.value;
  renderAll();
});

document.getElementById('theme-filter').addEventListener('change', (ev) => {
  state.theme = ev.target.value;
  renderAll();
});

document.getElementById('engine-filter').addEventListener('change', (ev) => {
  state.engine = ev.target.value;
  renderAll();
});

document.getElementById('search-input').addEventListener('input', (ev) => {
  state.search = ev.target.value;
  renderAll();
});

document.querySelectorAll('#mode-buttons button').forEach((btn) => {
  btn.addEventListener('click', () => {
    state.mode = btn.dataset.mode;
    renderStage();
  });
});

document.querySelectorAll('button[data-zoom]').forEach((btn) => {
  btn.addEventListener('click', () => {
    state.zoom = btn.dataset.zoom;
    renderStage();
  });
});

document.getElementById('btn-checker').addEventListener('click', () => {
  state.checker = !state.checker;
  renderStage();
});

function acceptToastFor(item) {
  return item.is_new_baseline
    ? 'Accepted baseline (new baseline created)'
    : 'Accepted baseline (backup saved)';
}

document.getElementById('btn-accept').addEventListener('click', () => {
  const item = currentItem();
  if (item) postAction('/api/accept', { id: item.id }, acceptToastFor(item), true);
});

document.getElementById('btn-reject').addEventListener('click', () => {
  const item = currentItem();
  if (item) postAction('/api/reject', { id: item.id }, 'Marked as rejected', true);
});

document.getElementById('btn-undo').addEventListener('click', () => {
  const item = currentItem();
  if (item) postAction('/api/undo', { id: item.id }, 'Undid review decision', false);
});

document.getElementById('btn-accept-all').addEventListener('click', () => {
  const pendingCount = state.items.filter(
    (i) => i.status === 'pending' && matchesDimensionFilters(i)
  ).length;
  if (pendingCount === 0) return;
  const scopeParts = [];
  if (state.project) scopeParts.push('project "' + state.project + '"');
  if (state.viewport) scopeParts.push('viewport "' + state.viewport + '"');
  if (state.theme) scopeParts.push('theme "' + state.theme + '"');
  if (state.engine) scopeParts.push('engine "' + state.engine + '"');
  const scope = scopeParts.length ? ' matching ' + scopeParts.join(', ') : '';
  if (!window.confirm('Accept all ' + pendingCount + ' pending baseline(s)' + scope + '? Backups will be saved so each can still be undone.')) {
    return;
  }
  const reqBody = {};
  if (state.project) reqBody.project = state.project;
  if (state.viewport) reqBody.viewport = state.viewport;
  if (state.theme) reqBody.theme = state.theme;
  if (state.engine) reqBody.engine = state.engine;
  postAction(
    '/api/accept-all',
    reqBody,
    (data) => {
      const count = typeof data.accepted_count === 'number' ? data.accepted_count : 0;
      const errs = Array.isArray(data.errors) ? data.errors : [];
      if (errs.length > 0) {
        return {
          text: 'Accepted ' + count + ' baseline(s), ' + errs.length + ' failed: ' + errs[0],
          isErr: true,
        };
      }
      return { text: 'Accepted ' + count + ' baseline(s)', isErr: false };
    },
    false
  );
});

(function initTheme() {
  const btn = document.getElementById('btn-theme');
  let theme = 'dark';
  try {
    theme = localStorage.getItem('playright-review-theme') || 'dark';
  } catch (_) {}
  function applyTheme(t) {
    if (t === 'light') {
      document.documentElement.setAttribute('data-theme', 'light');
      btn.textContent = 'Dark';
    } else {
      document.documentElement.removeAttribute('data-theme');
      btn.textContent = 'Light';
    }
    try {
      localStorage.setItem('playright-review-theme', t);
    } catch (_) {}
  }
  applyTheme(theme);
  btn.addEventListener('click', () => {
    theme = theme === 'light' ? 'dark' : 'light';
    applyTheme(theme);
  });
})();

document.addEventListener('keydown', (ev) => {
  if (ev.metaKey || ev.ctrlKey || ev.altKey) return;
  const tag = ev.target && ev.target.tagName ? ev.target.tagName.toLowerCase() : '';
  if (tag === 'input' || tag === 'textarea' || tag === 'select') return;
  const key = ev.key;
  if (key === '1') { state.mode = 'sbs'; renderStage(); }
  else if (key === '2') { state.mode = 'swipe'; renderStage(); }
  else if (key === '3') { state.mode = 'onion'; renderStage(); }
  else if (key === '4') { state.mode = 'diff'; renderStage(); }
  else if (key === '5' && state.matrix) { state.mode = 'matrix'; renderStage(); }
  else if (key === 'c' || key === 'C') { state.checker = !state.checker; renderStage(); }
  else if (key === 'j' || key === 'J' || key === 'ArrowDown') { ev.preventDefault(); moveSelection(1); }
  else if (key === 'k' || key === 'K' || key === 'ArrowUp') { ev.preventDefault(); moveSelection(-1); }
  else if (key === 'a' || key === 'A') {
    const item = currentItem();
    if (item && item.status !== 'accepted') {
      postAction('/api/accept', { id: item.id }, acceptToastFor(item), true);
    }
  } else if (key === 'r' || key === 'R') {
    const item = currentItem();
    if (item && item.status === 'pending') {
      postAction('/api/reject', { id: item.id }, 'Marked as rejected', true);
    }
  } else if (key === 'u' || key === 'U') {
    const item = currentItem();
    if (item && item.status !== 'pending') {
      postAction('/api/undo', { id: item.id }, 'Undid review decision', false);
    }
  }
});

fetchState();
</script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_runner::DiffPathsMeta;

    fn make_temp_dir(tag: &str) -> PathBuf {
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "pr-visual-review-ut-{tag}-{}-{id:x}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        fs::canonicalize(&dir).unwrap_or(dir)
    }

    fn write_solid_png(path: &Path, w: u32, h: u32, rgba: [u8; 4]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba(rgba));
        img.save(path).expect("save png");
    }

    fn sample_event(
        file: &str,
        title: &str,
        project: &str,
        error_msg: Option<&str>,
        diff_paths: Option<DiffPathsMeta>,
    ) -> TestResultEvent {
        TestResultEvent {
            event_type: "test_result".to_string(),
            file: file.to_string(),
            line: 12,
            title: title.to_string(),
            title_path: vec!["Visual".to_string(), title.to_string()],
            project_name: project.to_string(),
            engine: "chromium".to_string(),
            status: "failed".to_string(),
            retry: 0,
            duration_ms: 42,
            error_message: error_msg.map(str::to_string),
            error_location: None,
            locator: None,
            expected: None,
            actual: None,
            near_matches: None,
            heal_suggestions: Vec::new(),
            failure_som_path: None,
            diff_paths,
            telemetry_events: Vec::new(),
            attachments: Vec::new(),
            repeat_each_index: 0,
            diagnosis: None,
            visited_routes: Vec::new(),
        }
    }

    #[test]
    fn manifest_generation_redacts_secrets_and_computes_pixel_diff() {
        let ws = make_temp_dir("manifest-diff");
        let exp = ws.join("tests/__snapshots__/home.png");
        let act = ws.join("test-results/home-actual.png");
        let diff = ws.join("test-results/home-diff.png");

        // 4x4 = 16 pixels; change 4 pixels => diff_pixels = 4, diff_ratio = 0.25.
        write_solid_png(&exp, 4, 4, [10, 20, 30, 255]);
        let mut act_img = image::RgbaImage::from_pixel(4, 4, image::Rgba([10, 20, 30, 255]));
        for x in 0..4 {
            act_img.put_pixel(x, 0, image::Rgba([255, 0, 0, 255]));
        }
        fs::create_dir_all(act.parent().unwrap()).unwrap();
        act_img.save(&act).unwrap();
        write_solid_png(&diff, 4, 4, [255, 0, 255, 255]);

        let events = vec![sample_event(
            "tests/home.spec.ts",
            "renders https://app.example.com/?token=supersecret",
            "chromium",
            Some("Diff at https://app.example.com/?api_key=leak123"),
            Some(DiffPathsMeta {
                expected: exp.to_string_lossy().to_string(),
                actual: act.to_string_lossy().to_string(),
                diff: Some(diff.to_string_lossy().to_string()),
            }),
        )];

        let manifest = build_visual_manifest(&ws, &events);
        assert_eq!(manifest.version, 1);
        assert_eq!(manifest.items.len(), 1);
        let item = &manifest.items[0];
        assert!(!item.is_new_baseline);
        assert_eq!(item.expected_size, Some((4, 4)));
        assert_eq!(item.actual_size, Some((4, 4)));
        assert_eq!(item.diff_pixels, Some(4));
        assert_eq!(item.diff_ratio, Some(0.25));
        assert_eq!(item.status, VisualReviewStatus::Pending);
        assert!(!item.test_title.contains("supersecret"));
        assert!(!item.error_message.as_deref().unwrap_or("").contains("leak123"));

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn accept_backup_and_undo_restores_original_baseline() {
        let ws = make_temp_dir("accept-undo");
        let results_dir = ws.join("test-results");
        fs::create_dir_all(&results_dir).unwrap();

        let exp = ws.join("tests/__snapshots__/card.png");
        let act = results_dir.join("card-actual.png");
        write_solid_png(&exp, 2, 2, [0, 0, 255, 255]);
        write_solid_png(&act, 2, 2, [0, 255, 0, 255]);
        let orig_bytes = fs::read(&exp).unwrap();
        let actual_bytes = fs::read(&act).unwrap();
        assert_ne!(orig_bytes, actual_bytes);

        let mut item = VisualDiffItem {
            id: compute_item_id("tests/card.spec.ts", "card", "chromium", "tests/__snapshots__/card.png"),
            test_title: "card".to_string(),
            file: "tests/card.spec.ts".to_string(),
            line: 10,
            project: "chromium".to_string(),
            error_message: None,
            expected_path: exp.to_string_lossy().to_string(),
            actual_path: act.to_string_lossy().to_string(),
            diff_path: None,
            is_new_baseline: false,
            expected_size: Some((2, 2)),
            actual_size: Some((2, 2)),
            diff_pixels: Some(4),
            diff_ratio: Some(1.0),
            status: VisualReviewStatus::Pending,
            backup_path: None,
            backup_was_missing: false,
            matrix: None,
            snapshot_name: None,
        };

        accept_item_sync(&ws, &results_dir, &mut item).expect("accept");
        assert_eq!(item.status, VisualReviewStatus::Accepted);
        assert!(!item.backup_was_missing);
        let bp = PathBuf::from(item.backup_path.as_ref().expect("backup path set"));
        assert!(bp.is_file());
        assert_eq!(fs::read(&exp).unwrap(), actual_bytes);
        assert_eq!(fs::read(&bp).unwrap(), orig_bytes);

        undo_item_sync(&ws, &results_dir, &mut item).expect("undo");
        assert_eq!(item.status, VisualReviewStatus::Pending);
        assert!(item.backup_path.is_none());
        assert_eq!(fs::read(&exp).unwrap(), orig_bytes);
        assert!(!bp.exists());

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn new_baseline_accept_and_undo_deletes_created_file() {
        let ws = make_temp_dir("new-baseline");
        let results_dir = ws.join("test-results");
        fs::create_dir_all(&results_dir).unwrap();

        let exp = ws.join("tests/__snapshots__/brand-new.png");
        let act = results_dir.join("brand-new-actual.png");
        write_solid_png(&act, 3, 3, [200, 100, 50, 255]);
        assert!(!exp.exists());

        let mut item = VisualDiffItem {
            id: compute_item_id("tests/new.spec.ts", "new", "chromium", "tests/__snapshots__/brand-new.png"),
            test_title: "new".to_string(),
            file: "tests/new.spec.ts".to_string(),
            line: 5,
            project: "chromium".to_string(),
            error_message: None,
            expected_path: exp.to_string_lossy().to_string(),
            actual_path: act.to_string_lossy().to_string(),
            diff_path: None,
            is_new_baseline: true,
            expected_size: None,
            actual_size: Some((3, 3)),
            diff_pixels: None,
            diff_ratio: None,
            status: VisualReviewStatus::Pending,
            backup_path: None,
            backup_was_missing: false,
            matrix: None,
            snapshot_name: None,
        };

        accept_item_sync(&ws, &results_dir, &mut item).expect("accept new baseline");
        assert_eq!(item.status, VisualReviewStatus::Accepted);
        assert!(item.backup_was_missing);
        assert!(item.backup_path.is_none());
        assert!(exp.is_file());

        undo_item_sync(&ws, &results_dir, &mut item).expect("undo new baseline");
        assert_eq!(item.status, VisualReviewStatus::Pending);
        assert!(!item.backup_was_missing);
        assert!(!exp.exists());

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn workspace_escape_extension_and_symlink_guards_reject_unsafe_paths() {
        let ws = make_temp_dir("sec-guards");
        let outside = make_temp_dir("sec-outside");
        let outside_img = outside.join("secret.png");
        write_solid_png(&outside_img, 2, 2, [1, 2, 3, 255]);

        // Escape via relative traversal
        assert!(validate_expected_path(&ws, "../../outside.png").is_err());
        // Escape via absolute path
        assert!(validate_expected_path(&ws, &outside_img.to_string_lossy()).is_err());
        // Disallowed extension
        assert!(validate_expected_path(&ws, "tests/evil.svg").is_err());
        assert!(validate_expected_path(&ws, "tests/evil.html").is_err());
        // Valid new baseline path inside workspace
        assert!(validate_expected_path(&ws, "tests/__snapshots__/ok.png").is_ok());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link_file = ws.join("tests/link.png");
            fs::create_dir_all(link_file.parent().unwrap()).unwrap();
            symlink(&outside_img, &link_file).expect("symlink file");
            assert!(validate_expected_path(&ws, &link_file.to_string_lossy()).is_err());
            assert!(validate_source_image_path(&[ws.as_path()], &link_file.to_string_lossy()).is_err());

            let link_dir = ws.join("linked_dir");
            symlink(&outside, &link_dir).expect("symlink dir");
            let through_dir = link_dir.join("new.png");
            assert!(validate_expected_path(&ws, &through_dir.to_string_lossy()).is_err());
        }

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn post_origin_guard_blocks_cross_origin_and_cross_site() {
        let empty = HashMap::new();
        assert!(is_allowed_post_origin(&empty, "127.0.0.1", 9324));

        let mut same = HashMap::new();
        same.insert("origin".to_string(), "http://127.0.0.1:9324".to_string());
        same.insert("sec-fetch-site".to_string(), "same-origin".to_string());
        assert!(is_allowed_post_origin(&same, "127.0.0.1", 9324));

        let mut evil = HashMap::new();
        evil.insert("origin".to_string(), "https://evil.example".to_string());
        assert!(!is_allowed_post_origin(&evil, "127.0.0.1", 9324));

        let mut cross_site = HashMap::new();
        cross_site.insert("sec-fetch-site".to_string(), "cross-site".to_string());
        assert!(!is_allowed_post_origin(&cross_site, "127.0.0.1", 9324));
    }

    #[test]
    fn review_html_contains_zero_inner_html() {
        assert!(!REVIEW_HTML.contains("innerHTML"));
        assert!(!REVIEW_HTML.contains("outerHTML"));
        assert!(!REVIEW_HTML.contains("insertAdjacentHTML"));
    }

    #[test]
    fn undo_rejects_crafted_backup_path_outside_backup_dir() {
        let ws = make_temp_dir("undo-crafted-backup");
        let results_dir = ws.join("test-results");
        fs::create_dir_all(results_dir.join(VISUAL_BACKUP_DIRNAME)).unwrap();

        let exp = ws.join("tests/__snapshots__/hero.png");
        let act = results_dir.join("hero-actual.png");
        let victim = ws.join("public/logo.png");
        write_solid_png(&exp, 2, 2, [10, 20, 30, 255]);
        write_solid_png(&act, 2, 2, [40, 50, 60, 255]);
        write_solid_png(&victim, 2, 2, [200, 100, 50, 255]);
        let exp_before = fs::read(&exp).unwrap();
        let victim_before = fs::read(&victim).unwrap();

        let mut crafted = VisualDiffItem {
            id: compute_item_id("tests/hero.spec.ts", "hero", "chromium", "tests/__snapshots__/hero.png"),
            test_title: "hero".to_string(),
            file: "tests/hero.spec.ts".to_string(),
            line: 1,
            project: "chromium".to_string(),
            error_message: None,
            expected_path: exp.to_string_lossy().to_string(),
            actual_path: act.to_string_lossy().to_string(),
            diff_path: None,
            is_new_baseline: false,
            expected_size: Some((2, 2)),
            actual_size: Some((2, 2)),
            diff_pixels: Some(4),
            diff_ratio: Some(1.0),
            status: VisualReviewStatus::Accepted,
            backup_path: Some(victim.to_string_lossy().to_string()),
            backup_was_missing: false,
            matrix: None,
            snapshot_name: None,
        };

        let err = undo_item_sync(&ws, &results_dir, &mut crafted)
            .expect_err("crafted backup_path outside .playright-visual-backups must fail");
        assert!(err.contains("invalid backup path"));
        assert!(victim.is_file(), "victim image must not be deleted");
        assert_eq!(fs::read(&victim).unwrap(), victim_before);
        assert_eq!(fs::read(&exp).unwrap(), exp_before);

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn anchor_workspace_root_rejects_untrusted_manifest_root() {
        let ws = make_temp_dir("anchor-ws");
        let outside = make_temp_dir("anchor-outside");
        let nested = ws.join("packages/app");
        fs::create_dir_all(&nested).unwrap();

        assert_eq!(anchor_workspace_root(&ws, "/"), ws);
        assert_eq!(anchor_workspace_root(&ws, &outside.to_string_lossy()), ws);
        assert_eq!(anchor_workspace_root(&ws, ""), ws);
        assert_eq!(anchor_workspace_root(&ws, &nested.to_string_lossy()), nested);

        let _ = fs::remove_dir_all(&ws);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn validate_source_image_path_preserves_not_found_over_outside_root() {
        let ws = make_temp_dir("not-found-404");
        let results_dir = ws.join("test-results");
        fs::create_dir_all(&results_dir).unwrap();
        let missing = ws.join("tests/__snapshots__/missing.png");

        let err = validate_source_image_path(
            &[ws.as_path(), results_dir.as_path()],
            &missing.to_string_lossy(),
        )
        .expect_err("missing image should error");
        assert!(
            matches!(err, PathValidationError::NotFound(_)),
            "expected NotFound, got {err:?}"
        );

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn host_header_guard_blocks_dns_rebinding() {
        let mut ok = HashMap::new();
        ok.insert("host".to_string(), "127.0.0.1:9324".to_string());
        assert!(is_allowed_host_header(&ok, "127.0.0.1", 9324));

        let mut localhost = HashMap::new();
        localhost.insert("host".to_string(), "localhost:9324".to_string());
        assert!(is_allowed_host_header(&localhost, "127.0.0.1", 9324));

        let mut rebind = HashMap::new();
        rebind.insert("host".to_string(), "evil.rebind.example:9324".to_string());
        assert!(!is_allowed_host_header(&rebind, "127.0.0.1", 9324));
    }

    #[test]
    fn flaky_pass_retry_excluded_and_clean_run_removes_stale_manifest() {
        let ws = make_temp_dir("flaky-stale");
        let results_dir = ws.join("test-results");
        fs::create_dir_all(&results_dir).unwrap();
        let act = results_dir.join("flaky-actual.png");
        write_solid_png(&act, 2, 2, [1, 2, 3, 255]);

        let failed_attempt = sample_event(
            "tests/flaky.spec.ts",
            "flaky visual",
            "chromium",
            Some("mismatch"),
            Some(DiffPathsMeta {
                expected: ws.join("tests/__snapshots__/flaky.png").to_string_lossy().to_string(),
                actual: act.to_string_lossy().to_string(),
                diff: None,
            }),
        );
        let count1 = save_visual_manifest(&results_dir, &ws, std::slice::from_ref(&failed_attempt));
        assert_eq!(count1, 1);
        assert!(results_dir.join(VISUAL_MANIFEST_FILENAME).is_file());

        // Flaky test passes on retry -> excluded from manifest and stale manifest removed.
        let mut passed_retry = sample_event("tests/flaky.spec.ts", "flaky visual", "chromium", None, None);
        passed_retry.status = "passed".to_string();
        passed_retry.retry = 1;
        let count2 = save_visual_manifest(&results_dir, &ws, &[failed_attempt, passed_retry]);
        assert_eq!(count2, 0);
        assert!(!results_dir.join(VISUAL_MANIFEST_FILENAME).exists());

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn derive_snapshot_name_strips_matrix_prefixes_and_suffixes() {
        assert_eq!(
            derive_snapshot_name(
                "tests/__snapshots__/home.spec.ts/desktop-light-chromium-hero.png",
                "desktop-light-chromium",
                Some("desktop-light-chromium"),
            ),
            Some("hero".to_string())
        );
        assert_eq!(
            derive_snapshot_name(
                "tests/__snapshots__/home.spec.ts/web-app-mobile-dark-webkit-pricing-card.png",
                "web app-mobile-dark-webkit",
                Some("mobile-dark-webkit"),
            ),
            Some("pricing-card".to_string())
        );
        assert_eq!(
            derive_snapshot_name(
                "tests/__snapshots__/hero-desktop-dark-chromium.png",
                "desktop-dark-chromium",
                Some("desktop-dark-chromium"),
            ),
            Some("hero".to_string())
        );
        assert_eq!(
            derive_snapshot_name("tests/__snapshots__/plain.png", "chromium", None),
            Some("plain".to_string())
        );
    }

    #[test]
    fn matrix_manifest_builds_summary_groups_and_preserves_non_matrix_compat() {
        let ws = make_temp_dir("matrix-manifest");
        let results_dir = ws.join("test-results");
        fs::create_dir_all(&results_dir).unwrap();

        let mut cells: HashMap<String, MatrixCellMeta> = HashMap::new();
        let specs = [
            ("desktop-light-chromium", "desktop", 1280, 720, "light", "chromium", false, 1),
            ("desktop-dark-chromium", "desktop", 1280, 720, "dark", "chromium", false, 1),
            ("mobile-light-webkit", "mobile", 390, 844, "light", "webkit", true, 3),
            ("mobile-dark-webkit", "mobile", 390, 844, "dark", "webkit", true, 3),
        ];

        let mut events = Vec::new();
        for (id, vp, w, h, theme, engine, is_mobile, dpr) in specs {
            cells.insert(
                id.to_string(),
                MatrixCellMeta {
                    id: id.to_string(),
                    viewport: vp.to_string(),
                    width: w,
                    height: h,
                    theme: theme.to_string(),
                    engine: engine.to_string(),
                    is_mobile,
                    has_touch: is_mobile,
                    device_scale_factor: dpr,
                    base_project: None,
                },
            );
            let exp = ws.join(format!("tests/__snapshots__/home.spec.ts/{id}-hero.png"));
            let act = results_dir.join(format!("{id}-hero-actual.png"));
            write_solid_png(&exp, 4, 4, [10, 20, 30, 255]);
            write_solid_png(&act, 4, 4, [200, 20, 30, 255]);
            events.push(sample_event(
                "tests/home.spec.ts",
                "hero snapshot",
                id,
                Some("mismatch"),
                Some(DiffPathsMeta {
                    expected: exp.to_string_lossy().to_string(),
                    actual: act.to_string_lossy().to_string(),
                    diff: None,
                }),
            ));
        }

        let manifest = build_visual_manifest_with_matrix(&ws, &events, &cells);
        let summary = manifest.matrix.as_ref().expect("matrix summary populated");
        assert_eq!(summary.viewports, vec!["desktop", "mobile"]);
        assert_eq!(summary.themes, vec!["light", "dark"]);
        assert_eq!(summary.engines, vec!["chromium", "webkit"]);
        assert_eq!(manifest.items.len(), 4);
        for item in &manifest.items {
            assert_eq!(item.snapshot_name.as_deref(), Some("hero"));
            assert!(item.matrix.is_some());
        }

        let groups = compute_matrix_groups(&manifest.items);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].snapshot_name.as_deref(), Some("hero"));
        assert_eq!(groups[0].item_ids.len(), 4);
        assert_eq!(groups[0].pending, 4);
        assert_eq!(groups[0].accepted, 0);
        assert_eq!(groups[0].rejected, 0);

        let json_out = review_json_payload(&manifest).expect("review json payload");
        assert_eq!(json_out["matrix"]["viewports"], json!(["desktop", "mobile"]));
        assert_eq!(json_out["matrix_groups"].as_array().unwrap().len(), 1);

        // Non-matrix manifest omits matrix and matrix_groups for 100% backward compatibility.
        let plain = build_visual_manifest(&ws, &events[..1]);
        assert!(plain.matrix.is_none());
        assert!(plain.items[0].matrix.is_none());
        assert!(plain.items[0].snapshot_name.is_none());
        let plain_json = review_json_payload(&plain).expect("plain json payload");
        assert!(plain_json.get("matrix").is_none());
        assert!(plain_json.get("matrix_groups").is_none());

        let _ = fs::remove_dir_all(&ws);
    }

    #[test]
    fn load_visual_manifest_backfills_matrix_summary_and_snapshot_name() {
        let ws = make_temp_dir("matrix-backfill");
        let exp = ws.join("tests/__snapshots__/home.spec.ts/desktop-dark-chromium-nav.png");
        let act = ws.join("test-results/desktop-dark-chromium-nav-actual.png");
        write_solid_png(&exp, 2, 2, [0, 0, 0, 255]);
        write_solid_png(&act, 2, 2, [255, 255, 255, 255]);

        // Hand-written manifest with item.matrix but no top-level matrix or snapshot_name.
        let raw = json!({
            "version": 1,
            "generated_at_ms": 1700000000000u64,
            "workspace_root": ws.to_string_lossy(),
            "items": [{
                "id": "1122334455667788",
                "test_title": "Nav > renders",
                "file": ws.join("tests/home.spec.ts").to_string_lossy(),
                "line": 7,
                "project": "desktop-dark-chromium",
                "expected_path": exp.to_string_lossy(),
                "actual_path": act.to_string_lossy(),
                "is_new_baseline": false,
                "status": "pending",
                "matrix": {
                    "id": "desktop-dark-chromium",
                    "viewport": "desktop",
                    "width": 1280,
                    "height": 720,
                    "theme": "dark",
                    "engine": "chromium"
                }
            }]
        });
        let manifest_path = ws.join("test-results/.playright-visual.json");
        fs::create_dir_all(manifest_path.parent().unwrap()).unwrap();
        fs::write(&manifest_path, serde_json::to_string_pretty(&raw).unwrap()).unwrap();

        let (loaded, _) = load_visual_manifest(&ws, &manifest_path).expect("load matrix manifest");
        let summary = loaded.matrix.as_ref().expect("summary backfilled");
        assert_eq!(summary.viewports, vec!["desktop"]);
        assert_eq!(summary.themes, vec!["dark"]);
        assert_eq!(summary.engines, vec!["chromium"]);
        assert_eq!(loaded.items[0].snapshot_name.as_deref(), Some("nav"));

        let _ = fs::remove_dir_all(&ws);
    }
}
