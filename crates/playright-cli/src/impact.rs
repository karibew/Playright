//! Smart Test Selection (`playright test --impacted`).
//!
//! Maps git changes to impacted test specs using a 4-layer strategy:
//! 1. Direct spec file change.
//! 2. Transitive static ES/CJS import graph (`.ts/.tsx/.js/.jsx/.mjs/.cjs`).
//! 3. Route-to-source mapping via `.playright/impact-map.json` (routes visited at runtime).
//! 4. Global config / dependency manifest safety net (selects all specs).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
#[cfg(unix)]
use std::fs::File;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::test_runner::TestResultEvent;

const IMPACT_MAP_VERSION: u32 = 1;
const MAX_IMPORT_DEPTH: usize = 32;
const MAX_IMPORT_NODES: usize = 2000;
const MAX_ROUTES_PER_SPEC: usize = 256;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn now_unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn now_unix_secs_string() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{secs}")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImpactMap {
    pub version: u32,
    pub updated_at: String,
    #[serde(default)]
    pub specs: BTreeMap<String, SpecImpactEntry>,
}

impl Default for ImpactMap {
    fn default() -> Self {
        Self {
            version: IMPACT_MAP_VERSION,
            updated_at: now_unix_secs_string(),
            specs: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SpecImpactEntry {
    #[serde(default)]
    pub routes: Vec<String>,
    #[serde(default)]
    pub imports: Vec<String>,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct ImpactSelection {
    pub selected: Vec<PathBuf>,
    pub reasons: BTreeMap<PathBuf, Vec<String>>,
    pub base_used: String,
    pub changed_count: usize,
    pub global_trigger: Option<String>,
}

pub fn impact_map_path_for(cwd: &Path, override_path: Option<&Path>) -> PathBuf {
    if let Some(p) = override_path {
        return if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.join(p)
        };
    }
    if let Ok(raw) = std::env::var("PLAYRIGHT_IMPACT_MAP") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            return if p.is_absolute() { p } else { cwd.join(p) };
        }
    }
    cwd.join(".playright").join("impact-map.json")
}

/// Validate `--base <ref>` to prevent git option injection (e.g. `--output=...`).
pub fn validate_git_base_ref(base: &str) -> Result<String> {
    let trimmed = base.trim();
    if trimmed.is_empty() {
        anyhow::bail!("--base cannot be empty");
    }
    if trimmed.starts_with('-') {
        anyhow::bail!("Invalid --base ref '{trimmed}': git refs cannot start with '-'");
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        anyhow::bail!("Invalid --base ref '{trimmed}': whitespace or control characters are not allowed");
    }
    Ok(trimmed.to_string())
}

#[cfg(unix)]
struct FileLockGuard {
    _file: File,
}

#[cfg(unix)]
impl Drop for FileLockGuard {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::flock(self._file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(unix)]
fn acquire_sibling_lock(target: &Path) -> Result<FileLockGuard> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("impact-map.json");
    let lock_path = target.with_file_name(format!(".{file_name}.lock"));
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)
        .with_context(|| format!("failed to open lock file {}", lock_path.display()))?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if rc != 0 {
        anyhow::bail!(
            "failed to acquire lock on {}: {}",
            lock_path.display(),
            std::io::Error::last_os_error()
        );
    }
    Ok(FileLockGuard { _file: file })
}

fn write_atomic_0600(path: &Path, content: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("impact-map.json");
    let pid = std::process::id();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let now_ms = now_unix_millis();
    let tmp_path = path.with_file_name(format!(".{base_name}.tmp.{pid}.{now_ms}.{seq}"));

    let write_res = (|| -> Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = opts
            .open(&tmp_path)
            .with_context(|| format!("failed to create temp file {}", tmp_path.display()))?;
        file.write_all(content)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err)
            .with_context(|| format!("failed to rename temp file to {}", path.display()));
    }
    Ok(())
}

pub fn load_impact_map(path: &Path) -> ImpactMap {
    let Ok(raw) = fs::read_to_string(path) else {
        return ImpactMap::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

/// Returns `true` when the persisted impact map has recorded at least one runtime route,
/// indicating that runtime route coverage is warm rather than a cold/unpopulated cache.
pub fn impact_map_has_route_coverage(map: &ImpactMap) -> bool {
    map.specs.values().any(|entry| !entry.routes.is_empty())
}

/// Resolve the git repository root once (falling back to canonical `cwd` outside git repos)
/// so watch loops never spawn `git rev-parse` on every file save.
pub fn resolve_repo_root_once(cwd: &Path) -> PathBuf {
    git_repo_root_best_effort(cwd)
        .unwrap_or_else(|| fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf()))
}

/// Incremental `mtime`-indexed static import graph cache for sub-millisecond watch selection.
#[derive(Debug, Default, Clone)]
pub struct ImportGraphCache {
    entries: HashMap<PathBuf, (Option<SystemTime>, Vec<PathBuf>)>,
}

impl ImportGraphCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn direct_imports_for(&mut self, file: &Path, boundary_root: &Path) -> Vec<PathBuf> {
        let meta = fs::metadata(file).ok();
        let current_mtime = meta.as_ref().and_then(|m| m.modified().ok());
        if meta.is_none() {
            // File was deleted; return last known direct imports if cached, then evict on next pass.
            return self
                .entries
                .get(file)
                .map(|(_, imports)| imports.clone())
                .unwrap_or_default();
        }
        if let Some((cached_mtime, cached_imports)) = self.entries.get(file) {
            if cached_mtime.is_some() && *cached_mtime == current_mtime {
                return cached_imports.clone();
            }
        }
        let parsed = parse_direct_imports(file, boundary_root);
        self.entries
            .insert(file.to_path_buf(), (current_mtime, parsed.clone()));
        parsed
    }

    /// Evict deleted paths from the cache after a delta has been resolved.
    pub fn evict_deleted(&mut self, deleted: &[PathBuf], raw_root: &Path, canon_root: &Path) {
        for p in deleted {
            let rebased = rebase_path(p, raw_root, canon_root);
            self.entries.remove(p);
            self.entries.remove(&rebased);
        }
    }

    /// Collect all local files transitively imported by `entry_file`, reusing cached AST edges
    /// for files whose `mtime` has not changed.
    pub fn collect_transitive_imports(
        &mut self,
        entry_file: &Path,
        boundary_root: &Path,
    ) -> BTreeSet<PathBuf> {
        let mut visited: BTreeSet<PathBuf> = BTreeSet::new();
        let mut queue: VecDeque<(PathBuf, usize)> = VecDeque::new();

        let start = fs::canonicalize(entry_file).unwrap_or_else(|_| entry_file.to_path_buf());
        queue.push_back((start.clone(), 0));
        let mut seen: HashSet<PathBuf> = HashSet::new();
        seen.insert(start);

        while let Some((current, depth)) = queue.pop_front() {
            if depth >= MAX_IMPORT_DEPTH || visited.len() >= MAX_IMPORT_NODES {
                break;
            }
            for canon in self.direct_imports_for(&current, boundary_root) {
                if seen.insert(canon.clone()) {
                    visited.insert(canon.clone());
                    queue.push_back((canon, depth + 1));
                }
            }
        }

        visited
    }
}

fn git_repo_root_best_effort(cwd: &Path) -> Option<PathBuf> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    Some(fs::canonicalize(&raw).unwrap_or(raw))
}

/// Passively updates `.playright/impact-map.json` after a test run with observed routes
/// and resolved static imports per spec. Errors are non-fatal (best-effort telemetry).
pub fn record_impact_map(cwd: &Path, override_path: Option<&Path>, results: &[TestResultEvent]) {
    if results.is_empty() {
        return;
    }
    let map_path = impact_map_path_for(cwd, override_path);
    #[cfg(unix)]
    let _lock = match acquire_sibling_lock(&map_path) {
        Ok(g) => g,
        Err(_) => return,
    };

    let mut map = load_impact_map(&map_path);
    let now = now_unix_secs_string();
    let canon_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let key_root = git_repo_root_best_effort(cwd).unwrap_or_else(|| canon_cwd.clone());

    let mut per_spec_routes: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut per_spec_abs: BTreeMap<String, PathBuf> = BTreeMap::new();

    for r in results {
        let abs = if Path::new(&r.file).is_absolute() {
            PathBuf::from(&r.file)
        } else {
            cwd.join(&r.file)
        };
        let canon = fs::canonicalize(&abs).unwrap_or(abs);
        let rel = canon
            .strip_prefix(&key_root)
            .or_else(|_| canon.strip_prefix(&canon_cwd))
            .unwrap_or(&canon)
            .to_string_lossy()
            .replace('\\', "/");
        per_spec_abs.entry(rel.clone()).or_insert(canon);
        let route_set = per_spec_routes.entry(rel).or_default();
        for route in &r.visited_routes {
            if let Some(norm) = normalize_route_path(route) {
                if route_set.len() < MAX_ROUTES_PER_SPEC {
                    route_set.insert(norm);
                }
            }
        }
    }

    for (rel_spec, abs_spec) in per_spec_abs {
        let entry = map.specs.entry(rel_spec.clone()).or_default();
        if let Some(routes) = per_spec_routes.get(&rel_spec) {
            if !routes.is_empty() {
                let mut merged: BTreeSet<String> = entry.routes.iter().cloned().collect();
                for rt in routes {
                    if merged.len() < MAX_ROUTES_PER_SPEC {
                        merged.insert(rt.clone());
                    }
                }
                entry.routes = merged.into_iter().collect();
            }
        }
        let imports = collect_transitive_imports(&abs_spec, &key_root);
        entry.imports = imports
            .into_iter()
            .map(|p| {
                p.strip_prefix(&key_root)
                    .or_else(|_| p.strip_prefix(&canon_cwd))
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        entry.updated_at = now.clone();
    }

    map.version = IMPACT_MAP_VERSION;
    map.updated_at = now;

    if let Ok(json) = serde_json::to_vec_pretty(&map) {
        let _ = write_atomic_0600(&map_path, &json);
    }
}

/// Normalize a URL or pathname into a clean, secret-free route pathname (e.g. `/checkout`).
pub fn normalize_route_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("about:")
        || trimmed.starts_with("data:")
        || trimmed.starts_with("blob:")
    {
        return None;
    }
    let path_part = if let Some(idx) = trimmed.find("://") {
        let rest = &trimmed[idx + 3..];
        match rest.find('/') {
            Some(slash) => &rest[slash..],
            None => "/",
        }
    } else if trimmed.starts_with('/') {
        trimmed
    } else {
        return None;
    };
    let clean = path_part.split(['?', '#']).next().unwrap_or("/").trim();
    if clean.is_empty() {
        return Some("/".to_string());
    }
    let trimmed_trailing = if clean.len() > 1 {
        clean.trim_end_matches('/')
    } else {
        clean
    };
    Some(trimmed_trailing.to_lowercase())
}

fn parse_nul_delimited_paths(buf: &[u8], repo_root: &Path, out: &mut BTreeSet<PathBuf>) {
    for raw_entry in buf.split(|b| *b == 0) {
        if raw_entry.is_empty() {
            continue;
        }
        let rel = String::from_utf8_lossy(raw_entry);
        let rel = rel.trim();
        if rel.is_empty() {
            continue;
        }
        let abs = repo_root.join(rel);
        out.insert(fs::canonicalize(&abs).unwrap_or(abs));
    }
}

/// Run git to collect changed + untracked files relative to `explicit_base` (or auto-detected base).
fn collect_git_changed_files(
    cwd: &Path,
    explicit_base: Option<&str>,
) -> Result<(PathBuf, String, Vec<PathBuf>)> {
    let root_out = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .output()
        .map_err(|e| anyhow::anyhow!("--impacted requires git: {e}"))?;
    if !root_out.status.success() {
        anyhow::bail!("--impacted requires a git repository");
    }
    let raw_root = PathBuf::from(String::from_utf8_lossy(&root_out.stdout).trim());
    let repo_root = fs::canonicalize(&raw_root).unwrap_or(raw_root);

    let has_head = std::process::Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .current_dir(cwd)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    let untracked_out = std::process::Command::new("git")
        .args(["ls-files", "--others", "--exclude-standard", "--full-name", "-z", "--", ":/"])
        .current_dir(cwd)
        .output()?;
    if !untracked_out.status.success() {
        let stderr = String::from_utf8_lossy(&untracked_out.stderr);
        anyhow::bail!("git ls-files --others failed: {}", stderr.trim());
    }

    let mut changed: BTreeSet<PathBuf> = BTreeSet::new();
    parse_nul_delimited_paths(&untracked_out.stdout, &repo_root, &mut changed);

    if let Some(raw_base) = explicit_base {
        let base = validate_git_base_ref(raw_base)?;
        let diff_out = std::process::Command::new("git")
            .args(["diff", "--name-only", "-z", &base, "--"])
            .current_dir(cwd)
            .output()
            .map_err(|e| anyhow::anyhow!("failed to run git diff for --impacted: {e}"))?;
        if !diff_out.status.success() {
            let stderr = String::from_utf8_lossy(&diff_out.stderr);
            anyhow::bail!("git diff --name-only {base} failed: {}", stderr.trim());
        }
        parse_nul_delimited_paths(&diff_out.stdout, &repo_root, &mut changed);
        return Ok((repo_root, base, changed.into_iter().collect()));
    }

    if !has_head {
        // Unborn HEAD (new repo with 0 commits): collect staged + untracked files only.
        let cached_out = std::process::Command::new("git")
            .args(["diff", "--cached", "--name-only", "-z", "--"])
            .current_dir(cwd)
            .output()?;
        if cached_out.status.success() {
            parse_nul_delimited_paths(&cached_out.stdout, &repo_root, &mut changed);
        }
        return Ok((repo_root, "UNBORN".to_string(), changed.into_iter().collect()));
    }

    // Prefer working tree + staged changes vs HEAD if any exist; otherwise compare against default branch / HEAD~1.
    let head_diff = std::process::Command::new("git")
        .args(["diff", "--name-only", "-z", "HEAD", "--"])
        .current_dir(cwd)
        .output()?;
    if !head_diff.status.success() {
        let stderr = String::from_utf8_lossy(&head_diff.stderr);
        anyhow::bail!("git diff --name-only HEAD failed: {}", stderr.trim());
    }
    let has_local = !head_diff.stdout.is_empty() || !changed.is_empty();
    if has_local {
        parse_nul_delimited_paths(&head_diff.stdout, &repo_root, &mut changed);
        return Ok((repo_root, "HEAD".to_string(), changed.into_iter().collect()));
    }

    let mut chosen = None;
    for candidate in ["origin/main", "main", "origin/master", "master", "HEAD~1"] {
        let check = std::process::Command::new("git")
            .args(["rev-parse", "--verify", "--quiet", candidate])
            .current_dir(cwd)
            .output();
        if let Ok(out) = check {
            if out.status.success() {
                chosen = Some(candidate.to_string());
                break;
            }
        }
    }
    let base = chosen.unwrap_or_else(|| "HEAD".to_string());
    let range = if base == "HEAD" {
        "HEAD".to_string()
    } else {
        format!("{base}...HEAD")
    };
    let diff_out = std::process::Command::new("git")
        .args(["diff", "--name-only", "-z", &range, "--"])
        .current_dir(cwd)
        .output()
        .map_err(|e| anyhow::anyhow!("failed to run git diff for --impacted: {e}"))?;
    if !diff_out.status.success() {
        let stderr = String::from_utf8_lossy(&diff_out.stderr);
        anyhow::bail!("git diff --name-only {range} failed: {}", stderr.trim());
    }
    parse_nul_delimited_paths(&diff_out.stdout, &repo_root, &mut changed);
    Ok((repo_root, base, changed.into_iter().collect()))
}

/// Select impacted specs using the 4-layer strategy.
pub fn select_impacted_specs(
    cwd: &Path,
    explicit_base: Option<&str>,
    impact_map_override: Option<&Path>,
    specs: &[PathBuf],
) -> Result<ImpactSelection> {
    let (repo_root, base_used, changed_files) = collect_git_changed_files(cwd, explicit_base)?;
    let map_path = impact_map_path_for(cwd, impact_map_override);
    let impact_map = load_impact_map(&map_path);
    Ok(compute_impact_selection(
        cwd,
        &repo_root,
        &base_used,
        &changed_files,
        &impact_map,
        specs,
    ))
}

fn rebase_path(p: &Path, raw_root: &Path, canon_root: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(p) {
        return canon;
    }
    if let Ok(rel) = p.strip_prefix(raw_root) {
        return canon_root.join(rel);
    }
    p.to_path_buf()
}

/// Pure selection logic (testable without invoking git).
pub fn compute_impact_selection(
    cwd: &Path,
    repo_root: &Path,
    base_used: &str,
    changed_files: &[PathBuf],
    impact_map: &ImpactMap,
    specs: &[PathBuf],
) -> ImpactSelection {
    let mut cache = ImportGraphCache::new();
    select_watch_impacted_specs_with_base(
        cwd,
        repo_root,
        base_used,
        changed_files,
        impact_map,
        specs,
        &mut cache,
    )
}

/// Fast incremental watch-mode selection backed by `ImportGraphCache` (zero `git` subprocesses).
pub fn select_watch_impacted_specs(
    cwd: &Path,
    repo_root: &Path,
    changed_files: &[PathBuf],
    impact_map: &ImpactMap,
    specs: &[PathBuf],
    cache: &mut ImportGraphCache,
) -> ImpactSelection {
    select_watch_impacted_specs_with_base(
        cwd,
        repo_root,
        "watch",
        changed_files,
        impact_map,
        specs,
        cache,
    )
}

fn select_watch_impacted_specs_with_base(
    cwd: &Path,
    repo_root: &Path,
    base_used: &str,
    changed_files: &[PathBuf],
    impact_map: &ImpactMap,
    specs: &[PathBuf],
    cache: &mut ImportGraphCache,
) -> ImpactSelection {
    let canon_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let canon_root = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let changed_set: BTreeSet<PathBuf> = changed_files
        .iter()
        .map(|p| rebase_path(p, repo_root, &canon_root))
        .collect();

    // Layer 4: global config / dependency manifest safety net.
    if let Some(trigger) = find_global_config_trigger(&changed_set, &canon_root) {
        let mut reasons = BTreeMap::new();
        let reason = format!("global config/dependency changed ({trigger})");
        for spec in specs {
            reasons.insert(spec.clone(), vec![reason.clone()]);
        }
        return ImpactSelection {
            selected: specs.to_vec(),
            reasons,
            base_used: base_used.to_string(),
            changed_count: changed_set.len(),
            global_trigger: Some(trigger),
        };
    }

    // Derive candidate routes and semantic tokens from changed source files for Layer 3.
    let changed_route_hints: Vec<(String, Vec<String>, Vec<String>)> = changed_set
        .iter()
        .map(|p| {
            let rel = p
                .strip_prefix(&canon_root)
                .unwrap_or(p)
                .to_string_lossy()
                .replace('\\', "/");
            let (routes, tokens) = derive_route_hints_from_source(&rel);
            (rel, routes, tokens)
        })
        .collect();

    let mut selected = Vec::new();
    let mut reasons: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();

    for spec in specs {
        let canon_spec = fs::canonicalize(spec).unwrap_or_else(|_| spec.clone());
        let rel_root_spec = canon_spec
            .strip_prefix(&canon_root)
            .unwrap_or(&canon_spec)
            .to_string_lossy()
            .replace('\\', "/");
        let rel_cwd_spec = canon_spec
            .strip_prefix(&canon_cwd)
            .unwrap_or(&canon_spec)
            .to_string_lossy()
            .replace('\\', "/");

        let mut spec_reasons: Vec<String> = Vec::new();

        // Layer 1: direct spec change.
        if changed_set.contains(&canon_spec) {
            spec_reasons.push("spec file modified directly".to_string());
        }

        // Layer 2: transitive static import graph (mtime-cached).
        let transitive_imports = cache.collect_transitive_imports(&canon_spec, &canon_root);
        for imp in &transitive_imports {
            if changed_set.contains(imp) {
                let rel_imp = imp
                    .strip_prefix(&canon_root)
                    .unwrap_or(imp)
                    .to_string_lossy()
                    .replace('\\', "/");
                spec_reasons.push(format!("imports changed file ({rel_imp})"));
                break;
            }
        }

        // Layer 3: route & cached-import mapping from `.playright/impact-map.json`.
        let map_entry = impact_map
            .specs
            .get(&rel_root_spec)
            .or_else(|| impact_map.specs.get(&rel_cwd_spec));
        if let Some(entry) = map_entry {
            // Check cached imports (covers cases where files were moved/deleted).
            if spec_reasons.is_empty() {
                for cached_imp in &entry.imports {
                    let abs_root_imp = canon_root.join(cached_imp);
                    let abs_cwd_imp = canon_cwd.join(cached_imp);
                    let canon_root_imp = fs::canonicalize(&abs_root_imp).unwrap_or(abs_root_imp);
                    let canon_cwd_imp = fs::canonicalize(&abs_cwd_imp).unwrap_or(abs_cwd_imp);
                    if changed_set.contains(&canon_root_imp) || changed_set.contains(&canon_cwd_imp)
                    {
                        spec_reasons.push(format!("impact-map import changed ({cached_imp})"));
                        break;
                    }
                }
            }
            // Match visited routes against changed source file route hints.
            if !entry.routes.is_empty() {
                'route_match: for (rel_src, candidate_routes, candidate_tokens) in
                    &changed_route_hints
                {
                    for visited in &entry.routes {
                        if route_matches_hints(visited, candidate_routes, candidate_tokens) {
                            spec_reasons
                                .push(format!("covers route {visited} impacted by {rel_src}"));
                            break 'route_match;
                        }
                    }
                }
            }
        }

        if !spec_reasons.is_empty() {
            selected.push(spec.clone());
            reasons.insert(spec.clone(), spec_reasons);
        }
    }

    ImpactSelection {
        selected,
        reasons,
        base_used: base_used.to_string(),
        changed_count: changed_set.len(),
        global_trigger: None,
    }
}

fn find_global_config_trigger(changed: &BTreeSet<PathBuf>, repo_root: &Path) -> Option<String> {
    const GLOBAL_FILES: &[&str] = &[
        "package.json",
        "package-lock.json",
        "bun.lock",
        "bun.lockb",
        "pnpm-lock.yaml",
        "yarn.lock",
        "tsconfig.json",
    ];
    const GLOBAL_PREFIXES: &[&str] = &[
        "playright.config.",
        "playwright.config.",
        "next.config.",
        "vite.config.",
        "nuxt.config.",
        "svelte.config.",
        "astro.config.",
    ];

    for p in changed {
        let rel = p
            .strip_prefix(repo_root)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/");
        let file_name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if GLOBAL_FILES.contains(&file_name)
            || GLOBAL_PREFIXES.iter().any(|pref| file_name.starts_with(pref))
        {
            return Some(rel);
        }
    }
    None
}

fn parse_direct_imports(current: &Path, boundary_root: &Path) -> Vec<PathBuf> {
    let Ok(content) = fs::read_to_string(current) else {
        return Vec::new();
    };
    let parent_dir = current.parent().unwrap_or(boundary_root);
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for spec in extract_import_specifiers(&content) {
        let resolved_opt = if spec.starts_with('.') {
            resolve_local_module(parent_dir, &spec)
        } else if let Some(sub) = spec
            .strip_prefix("@/")
            .or_else(|| spec.strip_prefix("~/"))
        {
            resolve_local_module(&boundary_root.join("src"), sub)
                .or_else(|| resolve_local_module(boundary_root, sub))
        } else {
            None
        };
        if let Some(resolved) = resolved_opt {
            let canon = fs::canonicalize(&resolved).unwrap_or(resolved);
            if seen.insert(canon.clone()) {
                out.push(canon);
            }
        }
    }
    out
}

/// Recursively collect all local files transitively imported by `entry_file`.
pub fn collect_transitive_imports(entry_file: &Path, boundary_root: &Path) -> BTreeSet<PathBuf> {
    let mut cache = ImportGraphCache::new();
    cache.collect_transitive_imports(entry_file, boundary_root)
}

/// Extract relative/module specifiers from ES `import`/`export ... from`, `require(...)`, and `import(...)`.
pub fn extract_import_specifiers(source: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") || trimmed.starts_with('*') || trimmed.starts_with("/*") {
            continue;
        }
        for kw in [
            "from '",
            "from \"",
            "import '",
            "import \"",
            "require('",
            "require(\"",
            "import('",
            "import(\"",
        ] {
            let mut rest = trimmed;
            while let Some(idx) = rest.find(kw) {
                let quote = kw.as_bytes()[kw.len() - 1] as char;
                let after = &rest[idx + kw.len()..];
                if let Some(end) = after.find(quote) {
                    let spec = &after[..end];
                    if !spec.is_empty() {
                        out.push(spec.to_string());
                    }
                    rest = &after[end + 1..];
                } else {
                    break;
                }
            }
        }
    }
    out
}

fn resolve_local_module(base_dir: &Path, specifier: &str) -> Option<PathBuf> {
    let candidate = base_dir.join(specifier);
    if candidate.is_file() {
        return Some(candidate);
    }
    const EXTS: &[&str] = &[
        "ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "json", "vue", "svelte",
    ];
    if let Some(ext) = candidate.extension().and_then(|e| e.to_str()) {
        if ext == "js" || ext == "mjs" || ext == "cjs" {
            for ts_ext in ["ts", "tsx", "mts", "cts"] {
                let alt = candidate.with_extension(ts_ext);
                if alt.is_file() {
                    return Some(alt);
                }
            }
        }
    }
    for ext in EXTS {
        let with_ext = PathBuf::from(format!("{}.{ext}", candidate.display()));
        if with_ext.is_file() {
            return Some(with_ext);
        }
    }
    if candidate.is_dir() {
        for ext in EXTS {
            let idx = candidate.join(format!("index.{ext}"));
            if idx.is_file() {
                return Some(idx);
            }
        }
    }
    None
}

/// Derive candidate route paths and semantic path tokens from a repo-relative source file path.
pub fn derive_route_hints_from_source(rel_path: &str) -> (Vec<String>, Vec<String>) {
    let slash_path = rel_path.replace('\\', "/");
    let norm = slash_path.to_lowercase();
    let mut routes = Vec::new();
    let mut tokens = Vec::new();

    // Match framework route folders only at the start of the path or after a `/` boundary,
    // and avoid matching monorepo package names like `packages/app/src/components/...`.
    let route_roots = [
        "src/app/",
        "app/",
        "src/pages/",
        "pages/",
        "src/routes/",
        "routes/",
    ];
    for root in route_roots {
        let sub_opt = if let Some(rest) = norm.strip_prefix(root) {
            Some(rest)
        } else {
            norm.find(&format!("/{root}")).and_then(|idx| {
                let prefix = &norm[..idx];
                // Skip `packages/app/...` when followed by `src/`
                let after = &norm[idx + 1 + root.len()..];
                if root == "app/" && (prefix.ends_with("packages") || after.starts_with("src/")) {
                    None
                } else {
                    Some(after)
                }
            })
        };
        if let Some(sub) = sub_opt {
            if root == "app/" && sub.starts_with("src/") {
                continue;
            }
            let without_ext = match sub.rfind('.') {
                Some(dot) => &sub[..dot],
                None => sub,
            };
            let segments: Vec<&str> = without_ext
                .split('/')
                .filter(|s| !s.is_empty())
                .filter(|s| {
                    !(matches!(
                        *s,
                        "page"
                            | "route"
                            | "index"
                            | "layout"
                            | "+page"
                            | "+server"
                            | "+layout"
                    ) || (s.starts_with('(') && s.ends_with(')')))
                })
                .collect();
            let route = if segments.is_empty() {
                "/".to_string()
            } else {
                let mapped: Vec<&str> = segments
                    .iter()
                    .map(|s| {
                        if (s.starts_with('[') && s.ends_with(']'))
                            || s.starts_with(':')
                            || s.starts_with('$')
                        {
                            "*"
                        } else {
                            *s
                        }
                    })
                    .collect();
                format!("/{}", mapped.join("/"))
            };
            routes.push(route);
            break;
        }
    }

    if let Some(file_name) = slash_path.rsplit('/').next() {
        let stem = match file_name.rfind('.') {
            Some(dot) => &file_name[..dot],
            None => file_name,
        };
        for tok in split_identifier_tokens(stem) {
            if tok.len() >= 4 && !is_generic_stopword(&tok) {
                tokens.push(tok);
            }
        }
    }

    // When a component file has a generic stem like `src/components/checkout/Form.tsx`
    // or `src/features/billing/index.tsx`, derive semantic route tokens from its
    // immediate feature/domain folder name.
    if tokens.is_empty() {
        let parts: Vec<&str> = slash_path.split('/').filter(|s| !s.is_empty()).collect();
        if parts.len() >= 2 {
            for dir_seg in parts[..parts.len() - 1].iter().rev() {
                if is_generic_folder_name(dir_seg) {
                    continue;
                }
                for tok in split_identifier_tokens(dir_seg) {
                    if tok.len() >= 4 && !is_generic_stopword(&tok) && !is_generic_folder_name(&tok)
                    {
                        tokens.push(tok);
                    }
                }
                if !tokens.is_empty() {
                    break;
                }
            }
        }
    }

    (routes, tokens)
}

fn is_generic_folder_name(seg: &str) -> bool {
    matches!(
        seg.to_ascii_lowercase().as_str(),
        "src"
            | "app"
            | "pages"
            | "routes"
            | "components"
            | "component"
            | "features"
            | "feature"
            | "views"
            | "view"
            | "containers"
            | "container"
            | "modules"
            | "module"
            | "packages"
            | "package"
            | "apps"
            | "ui"
            | "lib"
            | "common"
            | "shared"
            | "utils"
            | "helpers"
            | "hooks"
            | "stores"
            | "store"
            | "styles"
            | "assets"
            | "tests"
            | "test"
            | "e2e"
            | "fixtures"
    )
}

fn split_identifier_tokens(stem: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in stem.chars() {
        if ch == '-' || ch == '_' || ch == '.' || ch == ' ' {
            if !current.is_empty() {
                tokens.push(current.to_lowercase());
                current.clear();
            }
        } else if ch.is_uppercase() && !current.is_empty() {
            tokens.push(current.to_lowercase());
            current.clear();
            current.push(ch);
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        tokens.push(current.to_lowercase());
    }
    tokens
}

fn is_generic_stopword(tok: &str) -> bool {
    matches!(
        tok,
        "index"
            | "page"
            | "route"
            | "layout"
            | "server"
            | "client"
            | "component"
            | "components"
            | "form"
            | "modal"
            | "view"
            | "list"
            | "item"
            | "card"
            | "button"
            | "input"
            | "utils"
            | "util"
            | "helper"
            | "helpers"
            | "types"
            | "type"
            | "config"
            | "styles"
            | "style"
            | "common"
            | "shared"
            | "main"
            | "test"
            | "spec"
            | "hooks"
            | "hook"
            | "store"
            | "state"
            | "data"
            | "model"
            | "service"
    )
}

fn route_matches_hints(
    visited: &str,
    candidate_routes: &[String],
    candidate_tokens: &[String],
) -> bool {
    let v = visited.to_lowercase();
    for cand in candidate_routes {
        if cand == "/" {
            if v == "/" {
                return true;
            }
            continue;
        }
        if route_pattern_matches(cand, &v) {
            return true;
        }
    }
    if !candidate_tokens.is_empty() {
        let segs: Vec<&str> = v.split('/').filter(|s| !s.is_empty()).collect();
        for tok in candidate_tokens {
            if segs.iter().any(|seg| {
                *seg == tok
                    || seg.starts_with(&format!("{tok}-"))
                    || seg.ends_with(&format!("-{tok}"))
            }) {
                return true;
            }
        }
    }
    false
}

fn route_pattern_matches(pattern: &str, visited: &str) -> bool {
    let pat_segs: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let vis_segs: Vec<&str> = visited.split('/').filter(|s| !s.is_empty()).collect();
    if pat_segs.is_empty() || vis_segs.len() < pat_segs.len() {
        return false;
    }
    for (p, v) in pat_segs.iter().zip(vis_segs.iter()) {
        if *p != "*" && *p != *v {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_temp_dir(label: &str) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "playright-impact-{label}-{}-{}-{seq}",
            std::process::id(),
            now_unix_millis()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validate_git_base_ref_blocks_option_injection() {
        assert!(validate_git_base_ref("main").is_ok());
        assert!(validate_git_base_ref("origin/main").is_ok());
        assert!(validate_git_base_ref("HEAD~3").is_ok());
        assert!(validate_git_base_ref("--output=/tmp/pwn").is_err());
        assert!(validate_git_base_ref("-c").is_err());
        assert!(validate_git_base_ref("").is_err());
        assert!(validate_git_base_ref("main --ext-diff").is_err());
    }

    #[test]
    fn transitive_import_graph_selects_spec_and_handles_cycles() {
        let root = make_temp_dir("imports");
        fs::create_dir_all(root.join("tests/helpers")).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();

        let spec = root.join("tests/checkout.spec.ts");
        let helper_a = root.join("tests/helpers/a.ts");
        let helper_b = root.join("tests/helpers/b.ts");
        let util = root.join("src/price.ts");
        let untouched = root.join("tests/about.spec.ts");

        fs::write(&spec, "import { foo } from './helpers/a';\n").unwrap();
        fs::write(&helper_a, "import { bar } from './b';\n").unwrap();
        fs::write(
            &helper_b,
            "import { foo } from './a';\nexport { calc } from '../../src/price.js';\n",
        )
        .unwrap();
        fs::write(&util, "export const calc = (x: number) => x;\n").unwrap();
        fs::write(&untouched, "import { test } from '@crewkit/playright';\n").unwrap();

        let sel = compute_impact_selection(
            &root,
            &root,
            "HEAD",
            &[util],
            &ImpactMap::default(),
            &[spec.clone(), untouched],
        );
        assert_eq!(sel.selected, vec![spec.clone()]);
        assert!(sel.reasons[&spec][0].contains("src/price.ts"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn route_hints_select_spec_from_impact_map() {
        let root = make_temp_dir("routes");
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::create_dir_all(root.join("app/checkout")).unwrap();

        let spec_checkout = root.join("tests/checkout.spec.ts");
        let spec_home = root.join("tests/home.spec.ts");
        let page_file = root.join("app/checkout/page.tsx");
        fs::write(&spec_checkout, "").unwrap();
        fs::write(&spec_home, "").unwrap();
        fs::write(&page_file, "").unwrap();

        let mut map = ImpactMap::default();
        map.specs.insert(
            "tests/checkout.spec.ts".to_string(),
            SpecImpactEntry {
                routes: vec!["/checkout".to_string(), "/api/orders".to_string()],
                imports: vec![],
                updated_at: String::new(),
            },
        );
        map.specs.insert(
            "tests/home.spec.ts".to_string(),
            SpecImpactEntry {
                routes: vec!["/".to_string()],
                imports: vec![],
                updated_at: String::new(),
            },
        );

        let sel = compute_impact_selection(
            &root,
            &root,
            "main",
            &[page_file],
            &map,
            &[spec_checkout.clone(), spec_home],
        );
        assert_eq!(sel.selected, vec![spec_checkout]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn monorepo_packages_app_does_not_produce_bogus_route() {
        let (routes, tokens) =
            derive_route_hints_from_source("packages/app/src/components/BillingModal.tsx");
        assert!(routes.is_empty(), "expected no route, got {routes:?}");
        assert_eq!(tokens, vec!["billing"]);
        assert!(route_matches_hints("/settings/billing", &routes, &tokens));
        assert!(!route_matches_hints("/settings/profile", &routes, &tokens));
    }

    #[test]
    fn global_config_change_selects_all_specs() {
        let root = make_temp_dir("global");
        fs::create_dir_all(root.join("tests")).unwrap();
        let s1 = root.join("tests/a.spec.ts");
        let s2 = root.join("tests/b.spec.ts");
        let pkg = root.join("package.json");
        fs::write(&s1, "").unwrap();
        fs::write(&s2, "").unwrap();
        fs::write(&pkg, "{}").unwrap();

        let sel = compute_impact_selection(
            &root,
            &root,
            "main",
            &[pkg],
            &ImpactMap::default(),
            &[s1.clone(), s2.clone()],
        );
        assert_eq!(sel.selected.len(), 2);
        assert_eq!(sel.global_trigger.as_deref(), Some("package.json"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn normalize_route_strips_origin_query_and_hash() {
        assert_eq!(
            normalize_route_path("https://example.com/checkout/confirm/?token=secret#step2"),
            Some("/checkout/confirm".to_string())
        );
        assert_eq!(normalize_route_path("about:blank"), None);
        assert_eq!(normalize_route_path("/"), Some("/".to_string()));
    }

    #[test]
    fn alias_imports_and_feature_folder_tokens_resolve_cleanly() {
        let root = make_temp_dir("alias-watch");
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::create_dir_all(root.join("src/helpers")).unwrap();
        fs::create_dir_all(root.join("src/components/checkout")).unwrap();

        let spec = root.join("tests/checkout.spec.ts");
        let other = root.join("tests/login.spec.ts");
        let aliased_helper = root.join("src/helpers/session.mts");
        let nested_form = root.join("src/components/checkout/Form.tsx");

        fs::write(&spec, "import { boot } from '@/helpers/session';\n").unwrap();
        fs::write(&other, "import { test } from '@crewkit/playright';\n").unwrap();
        fs::write(&aliased_helper, "export const boot = () => 1;\n").unwrap();
        fs::write(&nested_form, "export function Form() { return null; }\n").unwrap();

        let mut cache = ImportGraphCache::new();
        let sel1 = select_watch_impacted_specs(
            &root,
            &root,
            std::slice::from_ref(&aliased_helper),
            &ImpactMap::default(),
            &[spec.clone(), other.clone()],
            &mut cache,
        );
        assert_eq!(sel1.selected, vec![spec.clone()]);
        assert!(sel1.reasons[&spec][0].contains("src/helpers/session.mts"));

        // Component nested inside `checkout/Form.tsx` derives `checkout` token from parent folder.
        let mut map = ImpactMap::default();
        assert!(!impact_map_has_route_coverage(&map));
        map.specs.insert(
            "tests/checkout.spec.ts".to_string(),
            SpecImpactEntry {
                routes: vec!["/checkout".to_string()],
                imports: vec![],
                updated_at: String::new(),
            },
        );
        assert!(impact_map_has_route_coverage(&map));

        let sel2 = select_watch_impacted_specs(
            &root,
            &root,
            &[nested_form],
            &map,
            &[spec.clone(), other],
            &mut cache,
        );
        assert_eq!(sel2.selected, vec![spec]);

        let _ = fs::remove_dir_all(&root);
    }
}
