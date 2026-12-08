use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use playright_engine::EngineError;
use playright_protocol::ErrorCode;

#[derive(Debug, Clone)]
pub struct ChromiumLaunchConfig {
    pub binary_path: PathBuf,
    pub user_data_dir: PathBuf,
    pub headless: bool,
    pub renderer_process_limit: u32,
    pub js_max_old_space_mb: u32,
    pub gpu_mem_available_mb: u32,
}

pub fn discover_chrome_binary(
    runtime_dir: &Path,
    configured: &str,
) -> Result<PathBuf, EngineError> {
    if let Ok(env_path) = std::env::var("PLAYRIGHT_CHROME_PATH") {
        let p = PathBuf::from(&env_path);
        if p.exists() {
            return Ok(p);
        }
        return Err(EngineError::coded(
            ErrorCode::EngineUnavailable,
            format!("PLAYRIGHT_CHROME_PATH does not exist: {env_path}"),
            false,
        ));
    }

    if !configured.is_empty() && configured != "auto" {
        let p = PathBuf::from(configured);
        if p.exists() {
            return Ok(p);
        }
        return Err(EngineError::coded(
            ErrorCode::EngineUnavailable,
            format!("configured Chromium binary not found: {configured}"),
            false,
        ));
    }

    // Managed chrome-headless-shell under ~/.playright/browsers/
    let browsers_dir = runtime_dir.join("browsers");
    if let Ok(entries) = std::fs::read_dir(&browsers_dir) {
        for entry in entries.flatten() {
            let candidate = entry.path().join("chrome-headless-shell");
            if candidate.exists() {
                return Ok(candidate);
            }
        }
    }

    let mac_candidates = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        "/Applications/Arc.app/Contents/MacOS/Arc",
    ];
    for candidate in mac_candidates {
        let p = PathBuf::from(candidate);
        if p.exists() {
            return Ok(p);
        }
    }

    for bin in [
        "chrome-headless-shell",
        "google-chrome",
        "chromium",
        "chromium-browser",
    ] {
        if let Ok(out) = Command::new("which").arg(bin).output() {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !s.is_empty() {
                    return Ok(PathBuf::from(s));
                }
            }
        }
    }

    Err(EngineError::coded(
        ErrorCode::EngineUnavailable,
        "no Chromium/Chrome binary found; set PLAYRIGHT_CHROME_PATH or install Google Chrome",
        false,
    ))
}

pub fn build_chromium_args(cfg: &ChromiumLaunchConfig) -> Vec<String> {
    let mut args = vec![
        "--remote-debugging-pipe".to_string(),
        format!("--user-data-dir={}", cfg.user_data_dir.display()),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-sync".to_string(),
        "--disable-extensions".to_string(),
        "--disable-component-extensions-with-background-pages".to_string(),
        "--disable-default-apps".to_string(),
        "--disable-background-networking".to_string(),
        "--disable-background-timer-throttling".to_string(),
        "--disable-backgrounding-occluded-windows".to_string(),
        "--disable-renderer-backgrounding".to_string(),
        "--disable-breakpad".to_string(),
        "--disable-domain-reliability".to_string(),
        "--disable-ipc-flooding-protection".to_string(),
        "--metrics-recording-only".to_string(),
        "--mute-audio".to_string(),
        format!("--renderer-process-limit={}", cfg.renderer_process_limit),
        format!("--js-flags=--max-old-space-size={}", cfg.js_max_old_space_mb),
        format!("--force-gpu-mem-available-mb={}", cfg.gpu_mem_available_mb),
        "--disable-features=Translate,OptimizationHints,MediaRouter,DialMediaRouteProvider,InterestFeedContentSuggestions,AutofillServerCommunication,WebUIOmniboxPopup,TopChromeWebUI,PreloadTopChromeWebUI,SpareRendererForSitePerProcess".to_string(),
    ];
    let is_headless_shell = cfg
        .binary_path
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.contains("headless-shell") || s.contains("headless_shell"))
        .unwrap_or(false);
    if cfg.headless && !is_headless_shell {
        args.push("--headless=new".to_string());
    }
    args
}

/// Computes total physical memory footprint (on macOS via `proc_pid_rusage`, falling back to RSS)
/// across `root_pid` and all descendant processes.
pub fn process_tree_rss_bytes(root_pid: u32) -> u64 {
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
    let fallback_bytes = Command::new("ps")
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
        * 1024;
    pid_footprint_bytes(pid, fallback_bytes)
}

#[cfg(target_os = "macos")]
fn pid_footprint_bytes(pid: u32, fallback_bytes: u64) -> u64 {
    let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::proc_pid_rusage(
            pid as libc::c_int,
            libc::RUSAGE_INFO_V2,
            (&mut info as *mut libc::rusage_info_v2) as *mut libc::rusage_info_t,
        )
    };
    if rc == 0 && info.ri_phys_footprint > 0 {
        info.ri_phys_footprint
    } else {
        fallback_bytes
    }
}

#[cfg(not(target_os = "macos"))]
fn pid_footprint_bytes(_pid: u32, fallback_bytes: u64) -> u64 {
    fallback_bytes
}
