//! Instant watch-on-save runner (`playright test --watch`).
//!
//! Keeps `playrightd` warm and re-runs changed specs (or the active target set when a source
//! file changes or is deleted) without extra crate dependencies.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Result;
use playright_daemon::config::RuntimePaths;

use crate::test_runner::{run_test_command, TestCmdOpts};

const POLL_INTERVAL_MS: u64 = 300;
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
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".turbo",
];

fn is_watched_file(path: &Path) -> bool {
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
    if !matches!(ext, "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs") {
        return false;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name.contains(".spec.") || name.contains(".test.")
}

pub fn snapshot_mtimes(root: &Path, extra_skip_paths: &HashSet<PathBuf>) -> HashMap<PathBuf, SystemTime> {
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
                    if SKIP_DIRS.contains(&s) {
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

#[derive(Debug, Default, PartialEq, Eq)]
pub struct FileDelta {
    pub modified_or_added: Vec<PathBuf>,
    pub deleted: Vec<PathBuf>,
}

impl FileDelta {
    pub fn is_empty(&self) -> bool {
        self.modified_or_added.is_empty() && self.deleted.is_empty()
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

async fn snapshot_mtimes_async(
    root: PathBuf,
    extra_skip: HashSet<PathBuf>,
) -> HashMap<PathBuf, SystemTime> {
    tokio::task::spawn_blocking(move || snapshot_mtimes(&root, &extra_skip))
        .await
        .unwrap_or_default()
}

pub async fn run_watch_test_loop(paths: &RuntimePaths, mut base_opts: TestCmdOpts) -> Result<i32> {
    let cwd = std::env::current_dir()?;
    base_opts.suppress_html_open = true;

    let mut extra_skip = HashSet::new();
    if let Some(ref out) = base_opts.output_dir {
        let p = PathBuf::from(out);
        extra_skip.insert(if p.is_absolute() { p } else { cwd.join(p) });
    }

    eprintln!(
        "\n[playright watch] Watching {} for changes (Ctrl+C to exit)…",
        cwd.display()
    );

    // Initial run (interruptible by Ctrl+C)
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            eprintln!("\n[playright watch] Stopped.");
            return Ok(0);
        }
        res = run_test_command(paths, base_opts.clone()) => {
            if let Err(err) = res {
                eprintln!("[playright watch] Error: {err:#}");
            }
        }
    }

    // Clear one-shot filters after the initial run so subsequent saves don't get stuck at 0 tests
    base_opts.last_failed = false;
    base_opts.only_changed = None;
    base_opts.impacted = false;

    // Refresh snapshot AFTER the run so test-generated artifacts never trigger an infinite loop
    let mut prev = snapshot_mtimes_async(cwd.clone(), extra_skip.clone()).await;
    eprintln!("[playright watch] Waiting for file changes…");

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                eprintln!("\n[playright watch] Stopped.");
                return Ok(0);
            }
            _ = tokio::time::sleep(Duration::from_millis(POLL_INTERVAL_MS)) => {}
        }

        let curr = snapshot_mtimes_async(cwd.clone(), extra_skip.clone()).await;
        let delta = detect_file_delta(&prev, &curr);
        if delta.is_empty() {
            prev = curr;
            continue;
        }

        // Debounce multi-file saves (also interruptible by Ctrl+C)
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                eprintln!("\n[playright watch] Stopped.");
                return Ok(0);
            }
            _ = tokio::time::sleep(Duration::from_millis(150)) => {}
        }

        let curr = snapshot_mtimes_async(cwd.clone(), extra_skip.clone()).await;
        let delta = detect_file_delta(&prev, &curr);
        prev = curr;

        if delta.is_empty() {
            continue;
        }

        let changed_specs: Vec<String> = delta
            .modified_or_added
            .iter()
            .filter(|p| is_spec_file(p))
            .map(|p| {
                p.strip_prefix(&cwd)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .to_string()
            })
            .collect();

        let mut run_opts = base_opts.clone();
        // Only narrow targets to changed specs if no explicit CLI targets were given and no deletions/non-specs occurred
        if base_opts.targets.is_empty()
            && delta.deleted.is_empty()
            && !changed_specs.is_empty()
            && changed_specs.len() == delta.modified_or_added.len()
        {
            eprintln!(
                "\n[playright watch] Re-running changed spec(s): {}",
                changed_specs.join(", ")
            );
            run_opts.targets = changed_specs;
        } else {
            let sample = delta
                .modified_or_added
                .first()
                .or_else(|| delta.deleted.first())
                .map(|p| p.strip_prefix(&cwd).unwrap_or(p).display().to_string())
                .unwrap_or_else(|| "files".to_string());
            eprintln!("\n[playright watch] Change detected ({sample}) — re-running suite…");
        }

        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                eprintln!("\n[playright watch] Stopped.");
                return Ok(0);
            }
            res = run_test_command(paths, run_opts) => {
                if let Err(err) = res {
                    eprintln!("[playright watch] Error: {err:#}");
                }
            }
        }

        // Refresh mtime baseline after test execution so report/artifact writes never re-trigger
        prev = snapshot_mtimes_async(cwd.clone(), extra_skip.clone()).await;
        eprintln!("[playright watch] Waiting for file changes…");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
