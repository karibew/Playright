//! Ownership records for generated files. Never discover candidates by walking a
//! project, matching a suffix, or reading instructions out of a test's stdout.
use std::collections::BTreeMap;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::{PlayRightConfig, RuntimePaths};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Results,
    Frames,
    Hibernated,
    Profiles,
    Downloads,
    Temp,
    Logs,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub max_age_days: Option<u64>,
    pub max_mb: Option<u64>,
}

impl Kind {
    const ALL: [Self; 7] = [
        Self::Results,
        Self::Frames,
        Self::Hibernated,
        Self::Profiles,
        Self::Downloads,
        Self::Temp,
        Self::Logs,
    ];

    fn limits(self, cfg: &PlayRightConfig) -> (u64, u64) {
        let (days, mb) = match self {
            Self::Results => (14, 512),
            Self::Frames => (
                7,
                match cfg.daemon.frame_cache_max_mb {
                    0 => u64::MAX, // historical switch disabling the frame size limit
                    n => n as u64,
                },
            ),
            Self::Hibernated => (30, 128),
            Self::Profiles => (1, 256),
            Self::Downloads => (1, 256),
            Self::Temp => (1, 64),
            Self::Logs => (7, 16),
        };
        let limits = cfg.retention.get(&self).cloned().unwrap_or_default();
        (
            limits.max_age_days.unwrap_or(days).saturating_mul(86400),
            limits.max_mb.unwrap_or(mb).saturating_mul(1024 * 1024),
        )
    }
}

#[derive(Debug, Default, Serialize)]
pub struct Usage {
    pub bytes: u64,
    pub reclaimable_bytes: u64,
    pub reclaimed_bytes: u64,
    pub files: u64,
    pub candidates: u64,
    pub removed: u64,
}

#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub kinds: BTreeMap<Kind, Usage>,
    pub bytes: u64,
    pub reclaimable_bytes: u64,
    pub reclaimed_bytes: u64,
    pub errors: u64,
}

impl Report {
    pub fn display(&self, dry_run: bool) {
        println!("Managed disk usage (bytes)");
        for (kind, u) in &self.kinds {
            println!(
                "  {kind:?}  {} used, {} reclaimable, {} reclaimed",
                u.bytes, u.reclaimable_bytes, u.reclaimed_bytes
            );
        }
        println!(
            "Total  {} used, {} reclaimable, {} reclaimed, {} errors{}",
            self.bytes,
            self.reclaimable_bytes,
            self.reclaimed_bytes,
            self.errors,
            if dry_run { " (dry run)" } else { "" }
        );
    }
}

// A path alone is never proof. In particular a checkout may have been replaced,
// or a user may have edited a generated report in place since we wrote it.
#[derive(Debug, Serialize, Deserialize)]
struct Record {
    path: PathBuf,
    kind: Kind,
    dev: u64,
    ino: u64,
    ctime: i64,
    ctime_ns: i64,
    pid: u32,
    born: Option<SystemTime>,
}

fn index(paths: &RuntimePaths) -> PathBuf {
    paths.runtime_dir.join("retention-v1")
}

fn receipt(dir: &Path, path: &Path, kind: Kind) -> PathBuf {
    // Busy daemons need only the cache/log records, not every historical test report.
    let prefix = if matches!(kind, Kind::Frames | Kind::Logs) {
        "cache-"
    } else {
        ""
    };
    dir.join(format!(
        "{prefix}{:x}.json",
        Sha256::digest(path.as_os_str().as_bytes())
    ))
}

fn private_dir(dir: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(dir)?;
    let m = file.metadata()?;
    if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe retention directory",
        ));
    }
    Ok(file)
}

fn lock_index(paths: &RuntimePaths, create: bool) -> io::Result<File> {
    let dir = index(paths);
    if create {
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
    }
    let file = private_dir(&dir)?;
    file.lock()?;
    Ok(file)
}

// An OS lock goes away even on SIGKILL. Keep all results while any suite is
// using this runtime, including files written for it by the shared daemon.
pub fn begin_run(paths: &RuntimePaths) -> io::Result<File> {
    drop(lock_index(paths, true)?);
    let file = File::open(&paths.runtime_dir)?;
    file.lock_shared()?;
    Ok(file)
}

fn absolute(path: &Path) -> io::Result<PathBuf> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    Ok(parent
        .canonicalize()?
        .join(path.file_name().ok_or(io::ErrorKind::InvalidInput)?))
}

fn load(file: &Path) -> io::Result<Record> {
    let meta = file.symlink_metadata()?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.len() > 32768
        || meta.mode() & 0o077 != 0
        || meta.uid() != unsafe { libc::geteuid() }
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(serde_json::from_reader(
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(file)?,
    )?)
}

impl Record {
    fn save(dir: &Path, path: PathBuf, kind: Kind, m: &Metadata) -> io::Result<()> {
        let name = receipt(dir, &path, kind);
        let record = Self {
            path,
            kind,
            dev: m.dev(),
            ino: m.ino(),
            ctime: m.ctime(),
            ctime_ns: m.ctime_nsec(),
            pid: std::process::id(),
            born: m.created().ok(),
        };
        let tmp = name.with_extension(format!("{}.new", nonce()));
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        serde_json::to_writer(&mut f, &record)?;
        fs::rename(tmp, name)
    }

    // Limit the authority of a malformed record. In particular no type
    // grants recursive deletion of a supplied workspace or a saved login.
    fn in_scope(&self, runtime: &Path) -> bool {
        if !self.path.is_absolute() {
            return false;
        }
        let Some(name) = self.path.file_name().and_then(|s| s.to_str()) else {
            return false;
        };
        let parent = self.path.parent().unwrap();
        if self.tree() {
            let prefix = format!("pr-{}-", self.pid);
            if !name
                .strip_prefix(&prefix)
                .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_hexdigit()))
            {
                return false;
            }
            return match self.kind {
                Kind::Profiles => parent == runtime.join("chrome-profile"),
                Kind::Downloads => parent == runtime.join("playright-downloads"),
                Kind::Temp => {
                    parent == runtime
                        || parent == runtime.join("browsers")
                        || Path::new("/tmp")
                            .canonicalize()
                            .is_ok_and(|tmp| parent == tmp)
                }
                _ => false,
            };
        }
        match self.kind {
            Kind::Logs => {
                parent == runtime && matches!(name, "playrightd.log" | "playrightd-current.log")
            }
            Kind::Hibernated => {
                parent.starts_with(runtime.join("hibernated")) && name.ends_with(".msgpack")
            }
            Kind::Frames => {
                parent.starts_with(runtime.join("cache/frames")) && name.ends_with(".webp")
            }
            Kind::Temp => {
                name.starts_with(&format!("playright-match-{}-", self.pid))
                    && name.ends_with(".json")
            }
            Kind::Results => {
                let base = name
                    .split_once('-')
                    .filter(|(n, _)| n.parse::<u128>().is_ok())
                    .map_or(name, |(_, n)| n);
                !parent.starts_with(runtime.join("profiles"))
                    && !parent.starts_with(runtime.join("retention-v1"))
                    && (matches!(
                        base,
                        "results.json"
                            | "junit.xml"
                            | "failure-som.webp"
                            | "actual.webp"
                            | "expected.webp"
                            | "diff.webp"
                            | "trace.zip"
                            | "flight-trace.zip"
                            | "failure-capsule.json"
                    ) || base.starts_with("attachment-")
                        || name.starts_with("attachment-")
                        || base.ends_with("-trace.zip")
                        || base.ends_with("-failure-capsule.json"))
            }
            _ => false,
        }
    }

    fn tree(&self) -> bool {
        matches!(self.kind, Kind::Profiles | Kind::Downloads)
            || (self.kind == Kind::Temp
                && self
                    .path
                    .file_name()
                    .is_some_and(|n| n.as_bytes().starts_with(b"pr-")))
    }

    fn matches(&self, m: &Metadata) -> bool {
        if m.dev() != self.dev || m.ino() != self.ino || m.uid() != unsafe { libc::geteuid() } {
            return false;
        }
        if self.born.is_some() && self.born != m.created().ok() {
            return false;
        }
        if self.tree() {
            return m.is_dir() && m.mode() & 0o077 == 0;
        }
        m.is_file()
            && m.nlink() == 1
            && (self.kind == Kind::Logs
                || (m.ctime() == self.ctime && m.ctime_nsec() == self.ctime_ns))
    }

    fn current(&self) -> Option<Metadata> {
        let m = self.path.symlink_metadata().ok()?;
        if !self.matches(&m) || self.path.canonicalize().ok()? != self.path {
            return None;
        }
        if self.tree() {
            let marker = self.path.join(".playright-owner");
            let mark = marker.symlink_metadata().ok()?;
            if !mark.is_file() || mark.len() > 128 || fs::read_to_string(marker).ok()? != self.tag()
            {
                return None;
            }
        }
        Some(m)
    }

    fn tag(&self) -> String {
        format!("{}:{}:{}", self.pid, self.dev, self.ino)
    }
}

fn owned(dir: &Path, path: &Path, kind: Kind) -> bool {
    load(&receipt(dir, path, kind))
        .is_ok_and(|r| r.path == path && r.kind == kind && r.current().is_some())
}

/// Write only to a fresh location or one we still own. The temporary inode
/// also keeps a checkpoint atomic if the daemon is killed during the write.
pub fn write(paths: &RuntimePaths, kind: Kind, path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_inner(paths, kind, path, bytes, false)
}

/// Write a report at a fixed name the runner itself is configured to produce
/// (`results.json`, `junit.xml`): the new report atomically replaces whatever is
/// there, recorded or not, so readers never see stale results. A symlink or hard
/// link at that name is replaced, never followed. Anything else (a directory)
/// still fails.
pub fn write_report(paths: &RuntimePaths, kind: Kind, path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_inner(paths, kind, path, bytes, true)
}

// Remember the directory before the first temporary file lands in it: a writer killed
// mid-write leaves no record, and a directory whose records were all collected is no
// longer reachable through one.
fn remember_dir(index: &Path, path: &Path) -> io::Result<()> {
    let Some(parent) = path.parent() else { return Ok(()) };
    let marker = index.join(format!("dir-{:x}.dir", Sha256::digest(parent.as_os_str().as_bytes())));
    if marker.symlink_metadata().is_ok() {
        return Ok(());
    }
    let tmp = marker.with_extension(format!("{}.new", nonce()));
    let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    f.write_all(parent.as_os_str().as_bytes())?;
    fs::rename(tmp, marker)
}

fn write_inner(
    paths: &RuntimePaths,
    kind: Kind,
    path: &Path,
    bytes: &[u8],
    force: bool,
) -> io::Result<()> {
    let path = absolute(path)?;
    let _lock = lock_index(paths, true)?;
    let dir = index(paths);
    remember_dir(&dir, &path)?;
    let forced = force && path.symlink_metadata().is_ok_and(|m| !m.is_dir());
    let replace = forced || owned(&dir, &path, kind);
    let tmp = path.with_file_name(format!(".playright-{}-{}.tmp", std::process::id(), nonce()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        file.write_all(bytes)?;
        if replace && (forced || owned(&dir, &path, kind)) {
            fs::rename(&tmp, &path)?;
        } else {
            // Atomic no-clobber even if an unrelated file appeared in the meantime.
            fs::hard_link(&tmp, &path)?;
            fs::remove_file(&tmp)?;
        }
        let m = file.metadata()?;
        if let Err(e) = Record::save(&dir, path.clone(), kind, &m) {
            // Do not leave an unusable, apparently foreign output after a failed save.
            if path
                .symlink_metadata()
                .is_ok_and(|s| s.dev() == m.dev() && s.ino() == m.ino())
            {
                let _ = fs::remove_file(&path);
            }
            return Err(e);
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

/// Collision with a legacy file, a different runtime or an edited report.
/// Preserve it and return the actual destination to the caller.
pub fn artifact(
    paths: &RuntimePaths,
    kind: Kind,
    path: &Path,
    bytes: &[u8],
) -> io::Result<PathBuf> {
    match write(paths, kind, path, bytes) {
        Ok(()) => Ok(path.to_path_buf()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let name = path
                .file_name()
                .ok_or(io::ErrorKind::InvalidInput)?
                .to_string_lossy();
            let other = path.with_file_name(format!("{}-{name}", nonce()));
            write(paths, kind, &other, bytes)?;
            Ok(other)
        }
        Err(e) => Err(e),
    }
}

pub fn log_path(paths: &RuntimePaths) -> PathBuf {
    let fallback = paths.runtime_dir.join("playrightd-current.log");
    if fallback.exists()
        || (paths.log_path.exists()
            && !absolute(&paths.log_path).is_ok_and(|p| owned(&index(paths), &p, Kind::Logs)))
    {
        fallback
    } else {
        paths.log_path.clone()
    }
}

pub fn open_log(paths: &RuntimePaths) -> io::Result<File> {
    let _lock = lock_index(paths, true)?;
    let path = absolute(&log_path(paths))?;
    let mut options = OpenOptions::new();
    options
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW);
    match options.create_new(true).open(&path) {
        Ok(f) => {
            Record::save(&index(paths), path, Kind::Logs, &f.metadata()?)?;
            Ok(f)
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if owned(&index(paths), &path, Kind::Logs) {
                return options.create_new(false).open(path);
            }
            // Neither primary nor fallback log is owned (e.g., retention-v1 was wiped):
            // open fallback in append mode without recording ownership so we never brick
            // daemon startup and never reclaim an unowned log file.
            let meta = path.symlink_metadata()?;
            if meta.is_file() && meta.uid() == unsafe { libc::geteuid() } {
                return options.create_new(false).open(path);
            }
            Err(e)
        }
        Err(e) => Err(e),
    }
}

fn nonce() -> u128 {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed) as u128;
    (nanos << 24) | (seq & 0xff_ffff)
}

/// Chromium and WebKit write their own internal files. Give them a fresh,
/// private directory as the unit of ownership, never an existing profile.
pub fn browser_dir(paths: &RuntimePaths, kind: Kind) -> io::Result<PathBuf> {
    let root = match kind {
        Kind::Profiles => paths.chrome_profile_dir.clone(),
        Kind::Downloads => paths.runtime_dir.join("playright-downloads"),
        _ => return Err(io::ErrorKind::InvalidInput.into()),
    };
    private_tree(paths, kind, &root)
}

/// Normal exits discard scratch space immediately. On SIGKILL the ownership
/// record survives and the next collector observes that the process is gone.
pub struct ScratchDir<'a> {
    paths: &'a RuntimePaths,
    pub path: PathBuf,
}

impl<'a> ScratchDir<'a> {
    pub fn new(paths: &'a RuntimePaths, root: &Path) -> io::Result<Self> {
        Ok(Self {
            paths,
            path: private_tree(paths, Kind::Temp, root)?,
        })
    }
}

impl Drop for ScratchDir<'_> {
    fn drop(&mut self) {
        discard(self.paths, &self.path, Kind::Temp);
    }
}

fn private_tree(paths: &RuntimePaths, kind: Kind, root: &Path) -> io::Result<PathBuf> {
    let _lock = lock_index(paths, true)?;
    if kind == Kind::Downloads {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(root)?;
    }
    if !root.symlink_metadata()?.is_dir() && root != Path::new("/tmp") {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let path = root
        .canonicalize()?
        .join(format!("pr-{}-{:x}", std::process::id(), nonce()));
    fs::DirBuilder::new().mode(0o700).create(&path)?;
    let m = path.symlink_metadata()?;
    let dir = index(paths);
    Record::save(&dir, path.clone(), kind, &m)?;
    let r = load(&receipt(&dir, &path, kind))?;
    let mut marker = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path.join(".playright-owner"))?;
    marker.write_all(r.tag().as_bytes())?;
    Ok(path)
}

pub fn init_downloads(paths: &RuntimePaths) -> io::Result<()> {
    if playright_engine::DOWNLOAD_ROOT.get().is_some() {
        return Ok(());
    }
    let dir = browser_dir(paths, Kind::Downloads)?;
    if playright_engine::DOWNLOAD_ROOT.set(dir.clone()).is_err() {
        discard(paths, &dir, Kind::Downloads);
    }
    Ok(())
}

// A live browser deletes files while we count: an entry that vanishes is gone, not an error.
fn tree_bytes(path: &Path) -> io::Result<u64> {
    let mut total = 0u64;
    let items = match fs::read_dir(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        other => other?,
    };
    for item in items {
        let item = match item {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            other => other?,
        };
        let meta = match item.metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            other => other?,
        };
        if meta.is_dir() {
            total = total.saturating_add(tree_bytes(&item.path())?);
        } else if meta.is_file() {
            total = total.saturating_add(meta.len());
        }
    }
    Ok(total)
}

fn alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return true;
    }
    // Signal zero probes liveness. Treat a reused PID or access denial as busy.
    unsafe {
        libc::kill(pid as i32, 0) == 0
            || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
}

fn remove(record: &Record) -> io::Result<()> {
    if record.current().is_none() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    if record.kind == Kind::Logs {
        // Keep the open daemon descriptor valid (it uses O_APPEND).
        let f = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&record.path)?;
        if !record.matches(&f.metadata()?) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        f.set_len(0)
    } else if record.tree() {
        fs::remove_dir_all(&record.path)
    } else {
        fs::remove_file(&record.path)
    }
}

pub fn discard(paths: &RuntimePaths, path: &Path, kind: Kind) {
    let (Ok(_lock), Ok(path), Ok(runtime)) = (
        lock_index(paths, false),
        absolute(path),
        paths.runtime_dir.canonicalize(),
    ) else {
        return;
    };
    let name = receipt(&index(paths), &path, kind);
    let Ok(r) = load(&name) else { return };
    if r.path == path && r.kind == kind && r.in_scope(&runtime) && remove(&r).is_ok() {
        let _ = fs::remove_file(name);
    }
}

/// Legacy checkpoints may be read once but must never be reclaimed. A
/// private subdirectory shadows that legacy name even after the new checkpoint
/// is consumed, preventing old cookies from returning on the next restart.
pub(crate) fn checkpoint(paths: &RuntimePaths, sid: &str) -> PathBuf {
    let shadow = paths.hibernated_dir.join(sid);
    if shadow.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        let primary = shadow.join(format!("{sid}.msgpack"));
        if primary.symlink_metadata().is_ok()
            && !absolute(&primary).is_ok_and(|p| owned(&index(paths), &p, Kind::Hibernated))
        {
            return shadow.join(format!("{}-{sid}.msgpack", nonce()));
        }
        return primary;
    }
    paths.hibernated_dir.join(format!("{sid}.msgpack"))
}

pub(crate) fn consume_checkpoint(paths: &RuntimePaths, entry: &mut crate::session::SessionEntry) {
    if entry.hibernated_file.symlink_metadata().is_err() {
        return;
    }
    discard(paths, &entry.hibernated_file, Kind::Hibernated);
    if entry.hibernated_file.symlink_metadata().is_ok() {
        let dir = paths.hibernated_dir.join(&entry.session_id);
        let _ = fs::DirBuilder::new().mode(0o700).create(&dir);
        if dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            entry.hibernated_file = checkpoint(paths, &entry.session_id);
        }
    }
}

pub fn close_frames(paths: &RuntimePaths, session: &str) {
    let root = paths.frames_dir.join(session);
    for dir in [root.join("engine-diff"), root] {
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            continue;
        }
        if let Ok(items) = fs::read_dir(&dir) {
            for item in items.flatten() {
                discard(paths, &item.path(), Kind::Frames);
            }
        }
        let _ = fs::remove_dir(&dir);
    }
}

struct Candidate {
    receipt: PathBuf,
    record: Record,
    modified: SystemTime,
    bytes: u64,
    orphan: bool,
}

pub fn collect(paths: &RuntimePaths, cfg: &PlayRightConfig, dry_run: bool) -> io::Result<Report> {
    sweep(paths, cfg, dry_run, None, false)
}

pub(crate) fn maintain(state: &crate::session::DaemonState, idle: bool) -> io::Result<Report> {
    sweep(&state.paths, &state.config, false, Some(state), !idle)
}

// The daemon alone can evict a loaded COLD session. Remove both map entries
// together with its checkpoint. Skip sessions a caller is using or restoring.
fn evict(state: &crate::session::DaemonState, r: &Record) -> io::Result<bool> {
    let Some(sid) = r.path.file_stem().and_then(|s| s.to_str()) else {
        return Ok(false);
    };
    let Ok(mut sessions) = state.sessions.try_write() else {
        return Ok(false);
    };
    let Ok(mut fast) = state.fast_sessions.try_write() else {
        return Ok(false);
    };
    if let Some(handle) = sessions.get(sid) {
        if std::sync::Arc::strong_count(handle) != 1 {
            return Ok(false);
        }
        let Ok(entry) = handle.try_lock() else {
            return Ok(false);
        };
        if entry.pinned || entry.state != playright_protocol::TabLifecycleState::Cold {
            return Ok(false);
        }
    }
    remove(r)?;
    sessions.remove(sid);
    fast.remove(sid);
    Ok(true)
}

fn sweep(
    paths: &RuntimePaths,
    cfg: &PlayRightConfig,
    dry_run: bool,
    state: Option<&crate::session::DaemonState>,
    cache_only: bool,
) -> io::Result<Report> {
    if cfg.invalid_retention {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid config.toml, retention disabled",
        ));
    }
    let mut report = Report::default();
    for kind in Kind::ALL {
        report.kinds.insert(kind, Usage::default());
    }
    let _lock = match lock_index(paths, false) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(report),
        Err(e) => return Err(e),
    };
    let runtime = paths.runtime_dir.canonicalize()?;
    let runs = File::open(&paths.runtime_dir)?;
    let testing = runs.try_lock().is_err();
    let daemon = File::open(paths.runtime_dir.join("daemon-instance.lock"));
    let serving = match &daemon {
        Ok(f) => f.try_lock().is_err(),
        Err(e) => e.kind() != io::ErrorKind::NotFound,
    };
    // Startup takes the index lock before loading checkpoints. Do not
    // impersonate a running daemon for the duration of the whole scan.
    drop(daemon);
    let dir = index(paths);
    let mut candidates = Vec::new();
    // Directories we write temporary files into, to reclaim what a killed writer left.
    let mut written_dirs = std::collections::BTreeSet::new();
    for item in fs::read_dir(&dir)? {
        let item = item?;
        if cache_only && !item.file_name().as_bytes().starts_with(b"cache-") {
            continue;
        }
        let file = item.path();
        if file.extension().is_some_and(|s| s == "dir") {
            if let Ok(bytes) = fs::read(&file) {
                let known = PathBuf::from(std::ffi::OsStr::from_bytes(&bytes));
                if known.is_absolute() && known.is_dir() {
                    written_dirs.insert(known);
                } else if known.is_absolute() && !dry_run {
                    let _ = fs::remove_file(&file);
                }
            }
            continue;
        }
        if file.extension().is_none_or(|s| s != "json") {
            continue;
        }
        let Ok(r) = load(&file) else {
            report.errors += 1;
            continue;
        };
        if cache_only && !matches!(r.kind, Kind::Frames | Kind::Logs) {
            continue;
        }
        if receipt(&dir, &r.path, r.kind) != file || !r.in_scope(&runtime) {
            report.errors += 1;
            continue;
        }
        if !r.tree() {
            if let Some(parent) = r.path.parent() {
                written_dirs.insert(parent.to_path_buf());
            }
        }
        let Some(meta) = r.current() else {
            // A deleted, moved, edited or replaced file is no longer ours.
            if !dry_run && fs::remove_file(file).is_err() {
                report.errors += 1;
            }
            continue;
        };
        // Active browser trees can be changing while we count (both during daemon maintenance
        // and during `playright doctor` dry runs). Skip live trees instead of counting races as errors.
        if r.tree() && alive(r.pid) {
            continue;
        }
        let bytes = if r.tree() {
            match tree_bytes(&r.path) {
                Ok(n) => n,
                Err(_) => {
                    report.errors += 1;
                    continue;
                }
            }
        } else {
            meta.len()
        };
        let usage = report.kinds.entry(r.kind).or_default();
        usage.bytes = usage.bytes.saturating_add(bytes);
        usage.files += 1;
        let protected = match r.kind {
            Kind::Results => testing,
            Kind::Hibernated => serving && state.is_none(),
            Kind::Downloads | Kind::Profiles | Kind::Temp => alive(r.pid),
            Kind::Logs | Kind::Frames => false,
        };
        if !protected {
            candidates.push(Candidate {
                receipt: file,
                bytes,
                modified: meta.modified()?,
                orphan: matches!(r.kind, Kind::Temp | Kind::Downloads | Kind::Profiles),
                record: r,
            });
        }
    }
    candidates.sort_by(|a, b| {
        b.orphan
            .cmp(&a.orphan)
            .then(a.modified.cmp(&b.modified))
            .then(a.record.path.cmp(&b.record.path))
    });
    let now = SystemTime::now();
    for c in candidates {
        let kind = c.record.kind;
        let usage = report.kinds.entry(kind).or_default();
        let (age, cap) = kind.limits(cfg);
        let expired = now.duration_since(c.modified).unwrap_or_default().as_secs() >= age;
        if !c.orphan && !expired && usage.bytes.saturating_sub(usage.reclaimable_bytes) <= cap {
            continue;
        }
        if kind == Kind::Logs && c.bytes == 0 {
            continue;
        }
        if !dry_run {
            let result = match (kind, state) {
                (Kind::Hibernated, Some(st)) => evict(st, &c.record),
                _ => remove(&c.record).map(|_| true),
            };
            match result {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => {
                    report.errors += 1;
                    continue;
                }
            }
            if kind != Kind::Logs && fs::remove_file(&c.receipt).is_err() {
                report.errors += 1;
            }
            usage.reclaimed_bytes += c.bytes;
            usage.removed += 1;
        }
        usage.reclaimable_bytes += c.bytes;
        usage.candidates += 1;
    }
    if !cache_only {
        written_dirs.insert(runtime.clone());
        written_dirs.insert(paths.hibernated_dir.clone());
        written_dirs.insert(paths.frames_dir.clone());
        let usage = report.kinds.entry(Kind::Temp).or_default();
        for dir in &written_dirs {
            reclaim_stale_tmp(dir, now, dry_run, usage, &mut report.errors);
        }
        // Only a collector run by hand, with nothing serving or testing, may touch the
        // profile an older daemon used directly.
        if state.is_none() && !serving && !testing {
            reclaim_legacy_profile(paths, cfg, now, dry_run, &mut report);
        }
    }
    for usage in report.kinds.values() {
        report.bytes += usage.bytes;
        report.reclaimable_bytes += usage.reclaimable_bytes;
        report.reclaimed_bytes += usage.reclaimed_bytes;
    }
    Ok(report)
}

/// `.playright-<pid>-<nonce>.tmp` is the scratch name of `write`. A writer killed
/// between create and rename leaves it with no record, so no other rule finds it.
fn stale_tmp(name: &str, modified: SystemTime, now: SystemTime) -> bool {
    let Some(pid) = name
        .strip_prefix(".playright-")
        .and_then(|n| n.strip_suffix(".tmp"))
        .and_then(|n| n.split_once('-'))
        .and_then(|(pid, nonce)| (!nonce.is_empty()).then_some(pid))
        .and_then(|pid| pid.parse::<u32>().ok())
    else {
        return false;
    };
    // A reused pid must not keep it forever: no write takes a day.
    !alive(pid) || now.duration_since(modified).unwrap_or_default().as_secs() >= 86400
}

fn reclaim_stale_tmp(
    dir: &Path,
    now: SystemTime,
    dry_run: bool,
    usage: &mut Usage,
    errors: &mut u64,
) {
    let Ok(items) = fs::read_dir(dir) else { return };
    for item in items.flatten() {
        let name = item.file_name();
        let Some(name) = name.to_str().filter(|n| n.starts_with(".playright-")) else {
            continue;
        };
        let Ok(meta) = item.path().symlink_metadata() else { continue };
        if !meta.is_file()
            || meta.uid() != unsafe { libc::geteuid() }
            || !stale_tmp(name, meta.modified().unwrap_or(now), now)
        {
            continue;
        }
        usage.bytes = usage.bytes.saturating_add(meta.len());
        usage.files += 1;
        if !dry_run {
            if fs::remove_file(item.path()).is_err() {
                *errors += 1;
                continue;
            }
            usage.reclaimed_bytes += meta.len();
            usage.removed += 1;
        }
        usage.reclaimable_bytes += meta.len();
        usage.candidates += 1;
    }
}

/// Before per-launch `pr-*` directories, Chromium used `chrome-profile/` itself.
/// What is left at its top level has no record; reclaim it by the `Profiles` age.
fn reclaim_legacy_profile(
    paths: &RuntimePaths,
    cfg: &PlayRightConfig,
    now: SystemTime,
    dry_run: bool,
    report: &mut Report,
) {
    // Chromium's SingletonLock is a symlink to `host-<pid>`. A live pid (or one we may
    // not signal) means a browser from an older daemon may still be using the folder.
    if let Ok(target) = fs::read_link(paths.chrome_profile_dir.join("SingletonLock")) {
        let pid = target
            .to_string_lossy()
            .rsplit_once('-')
            .and_then(|(_, p)| p.parse::<u32>().ok());
        if pid.is_none_or(alive) {
            return;
        }
    }
    let Ok(items) = fs::read_dir(&paths.chrome_profile_dir) else {
        return;
    };
    let (age, _) = Kind::Profiles.limits(cfg);
    let usage = report.kinds.entry(Kind::Profiles).or_default();
    for item in items.flatten() {
        if item.file_name().as_bytes().starts_with(b"pr-") {
            continue;
        }
        let path = item.path();
        let Ok(meta) = path.symlink_metadata() else { continue };
        if meta.uid() != unsafe { libc::geteuid() } {
            continue;
        }
        let bytes = if meta.is_dir() {
            tree_bytes(&path).unwrap_or(0)
        } else {
            meta.len()
        };
        usage.bytes = usage.bytes.saturating_add(bytes);
        usage.files += 1;
        let modified = meta.modified().unwrap_or(now);
        if now.duration_since(modified).unwrap_or_default().as_secs() < age {
            continue;
        }
        if !dry_run {
            let removed = if meta.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
            if removed.is_err() {
                report.errors += 1;
                continue;
            }
            usage.reclaimed_bytes += bytes;
            usage.removed += 1;
        }
        usage.reclaimable_bytes += bytes;
        usage.candidates += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::DaemonState;

    fn test_paths(tag: &str) -> RuntimePaths {
        let paths = RuntimePaths::from_root(std::env::temp_dir().join(format!(
            "pr-{tag}-{}-{}",
            std::process::id(),
            nonce()
        )));
        paths.ensure_dirs().unwrap();
        paths
    }

    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    #[test]
    fn report_replaces_an_unrecorded_fixed_name_file_in_place() {
        // R-PR-1: after an upgrade the old `results.json` has no record. The report the runner
        // is configured to write must still replace it, or CI keeps reading stale results.
        let paths = test_paths("report");
        let results = paths.runtime_dir.join("test-results");
        fs::create_dir_all(&results).unwrap();
        let target = results.join("results.json");
        fs::write(&target, b"stale").unwrap();
        write_report(&paths, Kind::Results, &target, b"fresh").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"fresh");
        assert!(owned(&index(&paths), &target.canonicalize().unwrap(), Kind::Results));
        // Replaced again later: still in place, no stray temp file.
        write_report(&paths, Kind::Results, &target, b"fresher").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"fresher");
        assert_eq!(fs::read_dir(&results).unwrap().count(), 1);
        // A symlink at the fixed name is replaced, never followed.
        let victim = paths.runtime_dir.join("victim");
        fs::write(&victim, b"keep").unwrap();
        fs::remove_file(&target).unwrap();
        std::os::unix::fs::symlink(&victim, &target).unwrap();
        write_report(&paths, Kind::Results, &target, b"again").unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
        assert_eq!(fs::read(&target).unwrap(), b"again");
        fs::remove_dir_all(paths.runtime_dir).unwrap();
    }

    #[test]
    fn gc_reclaims_temp_files_of_dead_writers_only() {
        // R-PR-2: a SIGKILL between create and rename leaves `.playright-<pid>-<n>.tmp` behind.
        let paths = test_paths("tmp");
        let results = paths.runtime_dir.join("out");
        fs::create_dir_all(&results).unwrap();
        write(&paths, Kind::Results, &results.join("results.json"), b"x").unwrap();
        let dead = results.join(format!(".playright-{}-1.tmp", dead_pid()));
        let live = results.join(format!(".playright-{}-2.tmp", std::process::id()));
        let other = results.join(".playright-notapid-3.tmp");
        for f in [&dead, &live, &other] {
            fs::write(f, b"partial").unwrap();
        }
        let cfg = PlayRightConfig::default();
        let preview = collect(&paths, &cfg, true).unwrap();
        assert!(dead.exists(), "dry run must not remove");
        assert_eq!(preview.kinds[&Kind::Temp].reclaimable_bytes, 7);
        let report = collect(&paths, &cfg, false).unwrap();
        assert_eq!(report.kinds[&Kind::Temp].reclaimed_bytes, 7);
        assert!(!dead.exists());
        assert!(live.exists() && other.exists());
        fs::remove_dir_all(paths.runtime_dir).unwrap();
    }

    #[test]
    fn walking_a_vanished_tree_is_not_an_error() {
        // R-PR-3: a live Chromium deletes files while the collector counts them.
        let paths = test_paths("walk");
        let gone = paths.runtime_dir.join("never-existed");
        assert_eq!(tree_bytes(&gone).unwrap(), 0);
        let tree = paths.runtime_dir.join("tree");
        fs::create_dir_all(tree.join("sub")).unwrap();
        fs::write(tree.join("sub/a"), b"abc").unwrap();
        assert_eq!(tree_bytes(&tree).unwrap(), 3);
        fs::remove_dir_all(paths.runtime_dir).unwrap();
    }

    #[test]
    fn gc_reclaims_the_legacy_chrome_profile_but_not_current_launch_dirs() {
        // R-PR-5: before per-launch `pr-*` dirs, Chromium used chrome-profile/ directly.
        let paths = test_paths("legacy");
        let mine = browser_dir(&paths, Kind::Profiles).unwrap();
        fs::write(mine.join("Cookies"), b"live").unwrap();
        let legacy = paths.chrome_profile_dir.join("Default");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("History"), b"12345").unwrap();
        fs::write(paths.chrome_profile_dir.join("SingletonLock"), b"x").unwrap();
        let mut cfg = PlayRightConfig::default();
        cfg.retention.entry(Kind::Profiles).or_default().max_age_days = Some(0);
        let preview = collect(&paths, &cfg, true).unwrap();
        assert_eq!(preview.kinds[&Kind::Profiles].reclaimable_bytes, 6);
        assert!(legacy.exists(), "dry run must not remove");
        let report = collect(&paths, &cfg, false).unwrap();
        assert_eq!(report.kinds[&Kind::Profiles].reclaimed_bytes, 6);
        assert!(!legacy.exists());
        assert!(!paths.chrome_profile_dir.join("SingletonLock").exists());
        assert!(mine.join("Cookies").exists(), "a live launch dir is never touched");
        // Nothing is reclaimed while a daemon is serving: it may still be the old one.
        let again = paths.chrome_profile_dir.join("Default");
        fs::create_dir_all(&again).unwrap();
        let _serving = File::create(paths.runtime_dir.join("daemon-instance.lock")).unwrap();
        _serving.lock().unwrap();
        let busy = collect(&paths, &cfg, false).unwrap();
        assert_eq!(busy.kinds[&Kind::Profiles].reclaimed_bytes, 0);
        assert!(again.exists());
        fs::remove_dir_all(paths.runtime_dir).unwrap();
    }

    #[test]
    fn legacy_profile_is_kept_while_its_browser_lives() {
        // R-daemon-2: a Chromium that outlived a SIGKILLed daemon still uses the folder.
        let paths = test_paths("singleton");
        let legacy = paths.chrome_profile_dir.join("Default");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("History"), b"1").unwrap();
        let lock = paths.chrome_profile_dir.join("SingletonLock");
        std::os::unix::fs::symlink(format!("host-{}", std::process::id()), &lock).unwrap();
        let mut cfg = PlayRightConfig::default();
        cfg.retention.entry(Kind::Profiles).or_default().max_age_days = Some(0);
        write(&paths, Kind::Results, &paths.runtime_dir.join("results.json"), b"x").unwrap();
        assert_eq!(collect(&paths, &cfg, false).unwrap().kinds[&Kind::Profiles].removed, 0);
        assert!(legacy.exists());
        fs::remove_file(&lock).unwrap();
        std::os::unix::fs::symlink(format!("host-{}", dead_pid()), &lock).unwrap();
        assert!(collect(&paths, &cfg, false).unwrap().kinds[&Kind::Profiles].removed >= 1);
        assert!(!legacy.exists());
        fs::remove_dir_all(paths.runtime_dir).unwrap();
    }

    #[test]
    fn stale_temp_files_are_found_in_dirs_whose_records_are_gone() {
        // R-daemon-4: the directory is remembered from the first write, not from a live record.
        let paths = test_paths("tmpdir");
        let out = paths.runtime_dir.join("elsewhere");
        fs::create_dir_all(&out).unwrap();
        write(&paths, Kind::Results, &out.join("results.json"), b"x").unwrap();
        let mut cfg = PlayRightConfig::default();
        cfg.retention.entry(Kind::Results).or_default().max_age_days = Some(0);
        assert_eq!(collect(&paths, &cfg, false).unwrap().kinds[&Kind::Results].removed, 1);
        assert!(!out.join("results.json").exists());
        let dead = out.join(format!(".playright-{}-9.tmp", dead_pid()));
        fs::write(&dead, b"partial").unwrap();
        collect(&paths, &cfg, false).unwrap();
        assert!(!dead.exists());
        fs::remove_dir_all(paths.runtime_dir).unwrap();
    }

    #[test]
    fn startup_takes_the_index_lock_before_any_checkpoint_load() {
        // R-PR-12: `init_downloads` (via `browser_dir`) must wait for a running collector, and
        // must run before `DaemonState::new` can load a checkpoint.
        let paths = test_paths("startup");
        let held = lock_index(&paths, true).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let p = paths.clone();
        let t = std::thread::spawn(move || {
            let dir = browser_dir(&p, Kind::Downloads).unwrap();
            tx.send(()).unwrap();
            dir
        });
        assert!(rx.recv_timeout(std::time::Duration::from_millis(300)).is_err());
        drop(held);
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        t.join().unwrap();
        let lib = include_str!("lib.rs");
        let init = lib.find("retention::init_downloads(").unwrap();
        let state = lib.find("DaemonState::new(").unwrap();
        assert!(init < state);
        fs::remove_dir_all(paths.runtime_dir).unwrap();
    }

    #[tokio::test]
    async fn idle_only_evicts_unleased_cold_sessions_and_never_revives_legacy_data() {
        let paths = RuntimePaths::from_root(std::env::temp_dir().join(format!(
            "pr-cold-{}-{}",
            std::process::id(),
            nonce()
        )));
        paths.ensure_dirs().unwrap();
        let legacy = paths.hibernated_dir.join("one.msgpack");
        fs::write(&legacy, b"old").unwrap();
        let mut cfg = PlayRightConfig::default();
        cfg.retention.entry(Kind::Hibernated).or_default().max_mb = Some(0);
        let state = DaemonState::new(paths.clone(), cfg);
        let arc = state.get_or_create_session("one").await;
        let shadow = {
            let mut entry = arc.lock().await;
            consume_checkpoint(&paths, &mut entry);
            entry.hibernated_file.clone()
        };
        assert_ne!(legacy, shadow);
        write(&paths, Kind::Hibernated, &shadow, b"new").unwrap();
        assert_eq!(maintain(&state, true).unwrap().reclaimed_bytes, 0);
        drop(arc);
        assert_eq!(maintain(&state, false).unwrap().reclaimed_bytes, 0);
        assert_eq!(maintain(&state, true).unwrap().reclaimed_bytes, 3);
        assert!(state.sessions.read().await.is_empty());
        assert!(state.fast_sessions.read().await.is_empty());
        assert!(!shadow.exists());
        assert_eq!(checkpoint(&paths, "one"), shadow);
        assert_eq!(fs::read(legacy).unwrap(), b"old");
        fs::remove_dir_all(paths.runtime_dir).unwrap();
    }
}
