//! Shared CLI utilities: atomic file writes, sibling file locking, ANSI stripping, base64,
//! and IEEE CRC-32 (re-exported from `playright-daemon`).

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use base64::Engine as _;

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Strips ANSI CSI escape sequences (`\x1b[...`) from terminal output.
pub(crate) fn strip_ansi(s: &str) -> String {
    if !s.contains('\x1b') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Standard base64 encoding via the workspace `base64` crate.
pub(crate) fn encode_base64(input: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(input)
}

/// IEEE CRC-32 (shared with `playright-daemon`).
pub(crate) fn crc32_ieee(data: &[u8]) -> u32 {
    playright_daemon::flight_recorder::crc32_ieee(data)
}

/// RAII guard for an exclusive `flock` on a sibling `.lock` file.
pub(crate) struct FileLockGuard {
    _file: File,
}

#[cfg(unix)]
impl Drop for FileLockGuard {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        // SAFETY: `self._file` is a valid open descriptor owned by this guard.
        unsafe {
            libc::flock(self._file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Walks existing ancestor directories of `dir` and rejects any symlink component
/// (allowing standard OS root symlinks such as `/tmp`, `/var`, `/etc` on macOS).
pub(crate) fn ensure_no_symlink_ancestors(dir: &Path) -> Result<()> {
    let mut cur = Some(dir);
    while let Some(p) = cur {
        if p.as_os_str().is_empty() || p == Path::new("/") || p == Path::new(".") {
            break;
        }
        match fs::symlink_metadata(p) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    let is_os_root_link = p == Path::new("/tmp")
                        || p == Path::new("/var")
                        || p == Path::new("/etc");
                    if !is_os_root_link {
                        bail!(
                            "refusing to write through symlinked ancestor directory `{}`",
                            p.display()
                        );
                    }
                } else if !meta.is_dir() {
                    bail!("ancestor path `{}` is not a directory", p.display());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("failed to stat {}", p.display())),
        }
        cur = p.parent();
    }
    Ok(())
}

/// Best-effort lookup of a custom `outputDir` configured in a root Playwright/PlayRight config
/// (used by standalone commands such as `playright flakes` and `--impacted` lookup).
pub(crate) fn detect_configured_output_dir(cwd: &Path) -> Option<std::path::PathBuf> {
    const CONFIG_NAMES: &[&str] = &[
        "playright.config.ts",
        "playright.config.mjs",
        "playright.config.js",
        "playright.config.cjs",
        "playwright.config.ts",
        "playwright.config.mjs",
        "playwright.config.js",
        "playwright.config.cjs",
    ];
    let canon_cwd = fs::canonicalize(cwd).ok()?;
    for name in CONFIG_NAMES {
        let cfg = cwd.join(name);
        let Ok(meta) = fs::symlink_metadata(&cfg) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&cfg) else {
            continue;
        };
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") || trimmed.starts_with('*') {
                continue;
            }
            let Some(pos) = trimmed.find("outputDir") else {
                continue;
            };
            let rest = trimmed[pos + "outputDir".len()..].trim_start();
            let Some(rest) = rest.strip_prefix(':') else {
                continue;
            };
            let rest = rest.trim_start();
            let Some(quote) = rest.chars().next().filter(|c| *c == '\'' || *c == '"') else {
                continue;
            };
            let inner = &rest[quote.len_utf8()..];
            let Some(end) = inner.find(quote) else {
                continue;
            };
            let rel = inner[..end].trim();
            if rel.is_empty() {
                continue;
            }
            let candidate = cwd.join(rel);
            if ensure_no_symlink_ancestors(&candidate).is_err() {
                continue;
            }
            if let Ok(canon) = fs::canonicalize(&candidate) {
                if canon.starts_with(&canon_cwd) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// Acquires an exclusive sibling `.lock` file (`0600`, `O_NOFOLLOW`) beside `target`.
pub(crate) fn acquire_sibling_lock(target: &Path) -> Result<FileLockGuard> {
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            ensure_no_symlink_ancestors(parent)?;
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create directory {}", parent.display()))?;
        }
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
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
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

/// Atomically writes `contents` to `path` via a unique sibling temp file + `fsync` + `rename`,
/// refusing to overwrite symlinks and preserving existing permissions when updating a file.
pub(crate) fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!("refusing to overwrite symlink `{}`", path.display());
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".playright-{}-{seq}.tmp", std::process::id()));
    let orig_perms = fs::metadata(path).ok().map(|m| m.permissions());
    let write_res = (|| -> Result<()> {
        let mut f = OpenOptions::new()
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
        return Err(err)
            .with_context(|| format!("failed to rename {} -> {}", tmp_path.display(), path.display()));
    }
    Ok(())
}

/// Atomically writes an artifact file with owner-only `0600` permissions (`ADR-006`),
/// rejecting symlinks on any ancestor directory as well as the target path.
pub(crate) fn write_atomic_0600(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    ensure_no_symlink_ancestors(parent)?;
    fs::create_dir_all(parent)?;
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!("refusing to write artifact to symlink `{}`", path.display());
    }
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".playright-{}-{seq}.tmp", std::process::id()));
    let write_res = (|| -> Result<()> {
        let mut open_opts = OpenOptions::new();
        open_opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open_opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut f = open_opts
            .open(&tmp_path)
            .with_context(|| format!("failed to create temp file {}", tmp_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(contents)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err)
            .with_context(|| format!("failed to rename {} -> {}", tmp_path.display(), path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomic_and_0600_write_cleanly_without_leftover_tmp() {
        let dir = std::env::temp_dir().join(format!("pr-util-ut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p1 = dir.join("plain.txt");
        let p2 = dir.join("secret.json");
        write_atomic(&p1, b"hello").unwrap();
        write_atomic_0600(&p2, b"{\"ok\":true}").unwrap();
        assert_eq!(fs::read(&p1).unwrap(), b"hello");
        assert_eq!(fs::read(&p2).unwrap(), b"{\"ok\":true}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&p2).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_0600_and_lock_reject_symlink_ancestor() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("pr-util-sym-{}", std::process::id()));
        let outside = base.join("outside");
        let workspace = base.join("workspace");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        let link = workspace.join("test-results");
        symlink(&outside, &link).unwrap();

        let target = link.join(".playright").join("history.jsonl");
        assert!(
            acquire_sibling_lock(&target).is_err(),
            "acquire_sibling_lock must reject symlinked grandparent directory"
        );
        assert!(
            write_atomic_0600(&target, b"{\"ok\":true}\n").is_err(),
            "write_atomic_0600 must reject symlinked grandparent directory"
        );
        assert!(
            !outside.join(".playright").exists(),
            "symlink target outside workspace must remain untouched"
        );
        let _ = fs::remove_dir_all(&base);
    }
}
