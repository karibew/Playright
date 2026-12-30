use std::collections::{HashMap, HashSet};
use std::process::Command;

pub fn snapshot_webkit_xpc_pids() -> HashSet<u32> {
    let Ok(output) = Command::new("ps").args(["-axo", "pid=,comm="]).output() else {
        return HashSet::new();
    };
    if !output.status.success() {
        return HashSet::new();
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut pids = HashSet::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        let Some((pid_str, comm)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        if comm.contains("com.apple.WebKit.") {
            if let Ok(pid) = pid_str.trim().parse::<u32>() {
                pids.insert(pid);
            }
        }
    }
    pids
}

/// Computes total physical footprint across the WebKit helper binary and newly spawned
/// `com.apple.WebKit.*` XPC processes (excluding XPC processes that existed prior to launch).
pub fn webkit_footprint_bytes(helper_pid: u32, baseline_xpc_pids: &HashSet<u32>) -> u64 {
    let mut total = single_process_rss_bytes(helper_pid);
    let Ok(output) = Command::new("ps")
        .args(["-axo", "pid=,rss=,comm="])
        .output()
    else {
        return total;
    };
    if !output.status.success() {
        return total;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        let trimmed = line.trim_start();
        let Some((pid_str, rest)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let rest = rest.trim_start();
        let Some((rss_str, comm)) = rest.split_once(char::is_whitespace) else {
            continue;
        };
        if comm.contains("com.apple.WebKit.") {
            if let (Ok(pid), Ok(rss_kb)) =
                (pid_str.parse::<u32>(), rss_str.parse::<u64>())
            {
                if !baseline_xpc_pids.contains(&pid) {
                    total += pid_footprint_bytes(pid, rss_kb * 1024);
                }
            }
        }
    }
    total
}

/// Non-blocking wrapper for collecting process-tree physical footprint without stalling Tokio.
pub async fn process_tree_rss_bytes_async(root_pid: u32) -> u64 {
    if root_pid == 0 {
        return 0;
    }
    tokio::task::spawn_blocking(move || process_tree_rss_bytes(root_pid))
        .await
        .unwrap_or(0)
}

/// Non-blocking wrapper for collecting WebKit + new XPC physical footprint without stalling Tokio.
pub async fn webkit_footprint_bytes_async(
    helper_pid: u32,
    baseline_xpc_pids: HashSet<u32>,
) -> u64 {
    tokio::task::spawn_blocking(move || webkit_footprint_bytes(helper_pid, &baseline_xpc_pids))
        .await
        .unwrap_or(0)
}

/// Computes total physical memory footprint (on macOS via `proc_pid_rusage`, falling back to RSS)
/// across `root_pid` and all descendant processes.
#[cfg(target_os = "linux")]
pub fn process_tree_rss_bytes(root_pid: u32) -> u64 {
    if root_pid == 0 {
        return 0;
    }
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut found_root = false;

    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(pid_str) = name.to_str() else {
                continue;
            };
            let Ok(pid) = pid_str.parse::<u32>() else {
                continue;
            };
            if pid == root_pid {
                found_root = true;
            }
            if let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) {
                if let Some(rparen) = stat.rfind(") ") {
                    let mut parts = stat[rparen + 2..].split_whitespace();
                    let _state = parts.next();
                    if let Some(Ok(ppid)) = parts.next().map(|s| s.parse::<u32>()) {
                        children.entry(ppid).or_default().push(pid);
                    }
                }
            }
        }
    }

    if !found_root {
        return 0;
    }

    let mut visited = HashSet::new();
    let mut stack = vec![root_pid];
    let mut total_bytes = 0u64;
    while let Some(pid) = stack.pop() {
        if !visited.insert(pid) {
            continue;
        }
        total_bytes += pid_footprint_bytes(pid, 0);
        if let Some(kids) = children.get(&pid) {
            stack.extend(kids.iter().copied());
        }
    }
    total_bytes
}

#[cfg(not(target_os = "linux"))]
pub fn process_tree_rss_bytes(root_pid: u32) -> u64 {
    if root_pid == 0 {
        return 0;
    }
    let Ok(output) = Command::new("ps")
        .args(["-axo", "pid=,ppid=,rss="])
        .output()
    else {
        return 0;
    };
    if !output.status.success() {
        return 0;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut rss_kb_map: HashMap<u32, u64> = HashMap::new();

    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let (Some(p), Some(pp), Some(r)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if let (Ok(pid), Ok(ppid), Ok(rss_kb)) =
            (p.parse::<u32>(), pp.parse::<u32>(), r.parse::<u64>())
        {
            children.entry(ppid).or_default().push(pid);
            rss_kb_map.insert(pid, rss_kb);
        }
    }

    let mut visited = HashSet::new();
    let mut stack = vec![root_pid];
    let mut total_bytes = 0u64;

    while let Some(pid) = stack.pop() {
        if !visited.insert(pid) {
            continue;
        }
        if let Some(kb) = rss_kb_map.get(&pid) {
            total_bytes += pid_footprint_bytes(pid, *kb * 1024);
        }
        if let Some(kids) = children.get(&pid) {
            stack.extend(kids.iter().copied());
        }
    }

    total_bytes
}

pub fn single_process_rss_bytes(pid: u32) -> u64 {
    if let Some(bytes) = pid_footprint_bytes_opt(pid) {
        return bytes;
    }
    Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()
        .and_then(|out| {
            String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse::<u64>()
                .ok()
        })
        .unwrap_or(0)
        * 1024
}

#[cfg(target_os = "macos")]
fn pid_footprint_bytes_opt(pid: u32) -> Option<u64> {
    let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::proc_pid_rusage(
            pid as libc::c_int,
            libc::RUSAGE_INFO_V2,
            (&mut info as *mut libc::rusage_info_v2) as *mut libc::rusage_info_t,
        )
    };
    if rc == 0 && info.ri_phys_footprint > 0 {
        Some(info.ri_phys_footprint)
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn pid_footprint_bytes_opt(pid: u32) -> Option<u64> {
    if let Ok(smaps) = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
        for line in smaps.lines() {
            if let Some(rest) = line.strip_prefix("Pss:") {
                if let Some(kb) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    return Some(kb * 1024);
                }
            }
        }
    }
    if let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) {
        let mut rss_anon_kb: Option<u64> = None;
        let mut rss_shmem_kb: u64 = 0;
        for line in status.lines() {
            if line.starts_with("State:\tZ") || line.starts_with("State: Z") {
                return Some(0);
            }
            if let Some(rest) = line.strip_prefix("RssAnon:") {
                if let Some(kb) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    rss_anon_kb = Some(kb);
                }
            } else if let Some(rest) = line.strip_prefix("RssShmem:") {
                if let Some(kb) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    rss_shmem_kb = kb;
                }
            }
        }
        if let Some(anon) = rss_anon_kb {
            return Some((anon + rss_shmem_kb) * 1024);
        }
    }
    None
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn pid_footprint_bytes_opt(_pid: u32) -> Option<u64> {
    None
}

pub fn pid_footprint_bytes(pid: u32, fallback_bytes: u64) -> u64 {
    pid_footprint_bytes_opt(pid).unwrap_or(fallback_bytes)
}
