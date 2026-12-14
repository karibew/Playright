//! Fallback if the separate reaper was itself killed. Never signal a group
//! based on a stale PID alone. Match the kernel's start time of its leader.
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
fn identity(pid: i32) -> Option<String> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as libc::c_int;
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    (n == size && info.pbi_start_tvsec > 0)
        .then(|| format!("{}.{}", info.pbi_start_tvsec, info.pbi_start_tvusec))
}

#[cfg(target_os = "linux")]
fn identity(pid: i32) -> Option<String> {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Field 22 (start ticks), after the potentially space-containing comm.
    let start = stat.rsplit_once(')')?.1.split_whitespace().nth(19)?;
    Some(format!("{}.{}", boot.trim(), start))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn identity(_pid: i32) -> Option<String> {
    None
}

pub(super) struct Marker(PathBuf);

impl Marker {
    pub(super) fn create(dir: &Path, pgid: i32) -> Option<Self> {
        let path = dir.join(format!("{pgid}.{}", identity(pgid)?));
        std::fs::File::create_new(&path).ok()?;
        Some(Self(path))
    }
}

impl Drop for Marker {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Called under the daemon instance lock before accepting connections.
pub(crate) fn reap(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
        return Err(std::io::Error::other(
            "unsafe web server recovery directory",
        ));
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((pid, stamp)) = name.to_str().and_then(|s| s.split_once('.')) else {
            continue;
        };
        let Ok(pid) = pid.parse::<i32>() else {
            continue;
        };
        if pid <= 1 || !entry.file_type()?.is_file() || entry.metadata()?.uid() != meta.uid() {
            continue;
        }
        if unsafe { libc::getpgid(pid) == pid && libc::getpgrp() != pid }
            && identity(pid).as_deref() == Some(stamp)
        {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        std::fs::remove_file(entry.path())?;
    }
    Ok(())
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    #[test]
    fn only_reap_the_recorded_generation() {
        let mut child = std::process::Command::new("sleep")
            .arg("10")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let dir = std::env::temp_dir().join(format!("playright-recovery-{pid}"));
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        std::fs::File::create_new(dir.join(format!("{pid}.stale"))).unwrap();
        reap(&dir).unwrap();
        assert!(child.try_wait().unwrap().is_none());
        let _marker = Marker::create(&dir, pid).unwrap();
        reap(&dir).unwrap();
        assert!(!child.wait().unwrap().success());
        std::fs::remove_dir(dir).unwrap();
    }
}
