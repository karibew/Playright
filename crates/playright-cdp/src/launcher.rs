use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use playright_engine::EngineError;
pub use playright_engine::process_mem::{
    process_tree_rss_bytes, process_tree_rss_bytes_async, single_process_rss_bytes,
};
use playright_protocol::ErrorCode;
use serde::{Deserialize, Serialize};

/// Chrome for Testing `chrome-headless-shell` build that this PlayRight release
/// installs and is tested against. `playright install chromium` downloads exactly
/// this version, so a pinned PlayRight version (and therefore a lockfile) fully
/// determines the managed browser. Bump it deliberately, as part of a release.
pub const PINNED_CHROME_HEADLESS_SHELL_VERSION: &str = "160.0.8195.19";

/// SHA-256 of the Chrome for Testing archive of the pinned build, per platform. The CfT
/// manifest publishes no checksum, so these pin the bytes the installer accepts (#102).
/// To bump the pinned build, run `scripts/chrome-headless-shell-pins.py --update <version>`: it
/// downloads the four archives and rewrites both versions and these hashes. A unit test checks
/// the two versions agree; the release workflow re-downloads the archives and checks the hashes
/// (`--check`) before publishing.
pub const PINNED_CHROME_HEADLESS_SHELL_SHA256_VERSION: &str = "160.0.8195.19";
pub const PINNED_CHROME_HEADLESS_SHELL_SHA256: &[(&str, &str)] = &[
    ("mac-arm64", "b3d3f679305164de15141ae6d47ee77684aeaf27df18385e0e511601e38ca3da"),
    ("mac-x64", "629f2a6151218b408261348f195c113d604ef6483b8f0d687b725c8f998b14fb"),
    ("linux64", "0809928b7d89fff5fbb0f135afd93b950be8d4260631eda83f9ab7bda23e5e2b"),
    ("linux-arm64", "ed459b696ed0f854e19facbd7f231b2282f1d707fe0c48d153e8ba4e872c846b"),
];

/// Pinned archive SHA-256 for a CfT platform key (`mac-arm64`, `linux64`, ...).
pub fn pinned_chrome_headless_shell_sha256(platform: &str) -> Option<&'static str> {
    PINNED_CHROME_HEADLESS_SHELL_SHA256
        .iter()
        .find(|(p, _)| *p == platform)
        .map(|(_, sha)| *sha)
}

/// File under `<runtime>/browsers/` naming the managed build directory that the
/// most recent `playright install chromium` selected (pinned or `--latest`).
pub const ACTIVE_MANAGED_BROWSER_FILE: &str = ".active";

/// Executable name inside each managed build directory.
pub const MANAGED_BROWSER_BIN: &str = "chrome-headless-shell";

const MANAGED_BROWSER_DIR_PREFIX: &str = "chrome-headless-shell-";

/// Directory under `<runtime>/browsers/` holding the managed build `version`.
/// Shared by the installer (writer) and the launcher (reader).
pub fn managed_browser_dir(browsers_dir: &Path, version: &str) -> PathBuf {
    browsers_dir.join(format!("{MANAGED_BROWSER_DIR_PREFIX}{version}"))
}

/// Managed build named by the `.active` marker, if it is well-formed and installed.
fn active_managed_browser(browsers_dir: &Path) -> Option<PathBuf> {
    let raw = std::fs::read_to_string(browsers_dir.join(ACTIVE_MANAGED_BROWSER_FILE)).ok()?;
    let name = raw.trim();
    let valid = name.starts_with(MANAGED_BROWSER_DIR_PREFIX)
        && !name.contains(['/', '\\'])
        && !name.contains("..");
    if !valid {
        return None;
    }
    let candidate = browsers_dir.join(name).join(MANAGED_BROWSER_BIN);
    candidate.is_file().then_some(candidate)
}

/// Controls whether default Chromium launch flags are suppressed (`launchOptions.ignoreDefaultArgs`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum IgnoreDefaultArgs {
    #[default]
    None,
    All,
    Filter(Vec<String>),
}

/// Supported `use.channel` / `launchOptions.channel` values.
pub const SUPPORTED_BROWSER_CHANNELS: &[&str] = &[
    "chrome",
    "chrome-beta",
    "chrome-dev",
    "chrome-canary",
    "msedge",
    "msedge-beta",
    "msedge-dev",
    "msedge-canary",
    "chromium",
    "chromium-headless-shell",
];

#[derive(Debug, Clone)]
pub struct ChromiumLaunchConfig {
    pub binary_path: PathBuf,
    pub user_data_dir: PathBuf,
    pub headless: bool,
    pub renderer_process_limit: u32,
    pub js_max_old_space_mb: u32,
    pub gpu_mem_available_mb: u32,
    /// Render with the GPU. Off, Chrome rasterizes in software (WebGL through SwiftShader, as
    /// Playwright allows): its GPU process alone held ~250 MB of a 15-session daemon on macOS.
    pub gpu: bool,
    /// Extra CLI arguments appended from `use.launchOptions.args`.
    pub extra_args: Vec<String>,
    /// Default argument suppression from `use.launchOptions.ignoreDefaultArgs`.
    pub ignore_default_args: IgnoreDefaultArgs,
    /// Auto-open DevTools for each tab (`use.launchOptions.devtools`).
    pub devtools: bool,
    /// Extra environment variables for the browser process (`use.launchOptions.env`).
    pub env: BTreeMap<String, String>,
    /// Proxy server URL (`use.launchOptions.proxy.server`).
    pub proxy_server: Option<String>,
    /// Proxy bypass list (`use.launchOptions.proxy.bypass`).
    pub proxy_bypass: Option<String>,
    /// Optional launch handshake timeout in milliseconds (`use.launchOptions.timeout`).
    pub launch_timeout_ms: Option<u64>,
}

pub fn discover_chrome_binary(
    runtime_dir: &Path,
    configured: &str,
) -> Result<PathBuf, EngineError> {
    discover_chrome_binary_for_mode(runtime_dir, configured, true)
}

fn parse_managed_browser_version(path: &Path) -> Vec<u64> {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let ver_str = name
        .strip_prefix(MANAGED_BROWSER_DIR_PREFIX)
        .unwrap_or(name);
    ver_str
        .split(['.', '-'])
        .filter_map(|part| part.parse::<u64>().ok())
        .collect()
}

/// Managed build in `browsers_dir`: the one the last `playright install` selected, then the
/// build pinned by this release, then the newest installed build.
fn find_managed_browser(browsers_dir: &Path) -> Option<PathBuf> {
    if let Some(active) = active_managed_browser(browsers_dir) {
        return Some(active);
    }
    let pinned = managed_browser_dir(browsers_dir, PINNED_CHROME_HEADLESS_SHELL_VERSION)
        .join(MANAGED_BROWSER_BIN);
    if pinned.is_file() {
        return Some(pinned);
    }
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(browsers_dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.starts_with(MANAGED_BROWSER_DIR_PREFIX))
        })
        .collect();
    dirs.sort_by(|a, b| {
        let va = parse_managed_browser_version(a);
        let vb = parse_managed_browser_version(b);
        vb.cmp(&va).then_with(|| b.cmp(a))
    });
    dirs.into_iter()
        .map(|dir| dir.join(MANAGED_BROWSER_BIN))
        .find(|candidate| candidate.is_file())
}

fn which(bin: &str) -> Option<PathBuf> {
    let out = Command::new("which").arg(bin).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then(|| PathBuf::from(s))
}

/// Owned by this user, and neither group- nor world-writable: safe to run binaries from.
fn owned_and_private(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(dir).is_ok_and(|m| {
        // SAFETY: geteuid has no preconditions.
        m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o022 == 0
    })
}

/// The browsers dir shared by every runtime dir of this user: `~/.playright/browsers`.
/// `playright install` writes there when no `PLAYRIGHT_RUNTIME_DIR` is set, and so does the
/// automatic install.
pub fn shared_browsers_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".playright").join("browsers"))
}

/// A Chrome for Testing `chrome-headless-shell` binary (managed, on PATH, or Playwright's
/// `chromium_headless_shell` build), as opposed to a full browser run with `--headless=new`.
pub fn is_headless_shell_binary(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.contains("headless-shell") || s.contains("headless_shell"))
}

/// Returns `true` when user launch args request loading unpacked Chrome extensions
/// (`--load-extension` / `--disable-extensions-except`).
pub fn has_extension_args(args: &[String]) -> bool {
    args.iter().any(|arg| {
        arg == "--load-extension"
            || arg.starts_with("--load-extension=")
            || arg == "--disable-extensions-except"
            || arg.starts_with("--disable-extensions-except=")
    })
}

pub fn discover_chrome_binary_for_mode(
    runtime_dir: &Path,
    configured: &str,
    headless: bool,
) -> Result<PathBuf, EngineError> {
    discover_chrome_binary_for_options(runtime_dir, configured, headless, false)
}

/// Discovers a Chrome/Chromium binary, optionally preferring a full Chrome/Chromium build
/// (run with `--headless=new` when headless) over `chrome-headless-shell` when features such as
/// Chrome extensions require full browser support.
pub fn discover_chrome_binary_for_options(
    runtime_dir: &Path,
    configured: &str,
    headless: bool,
    prefer_full_browser: bool,
) -> Result<PathBuf, EngineError> {
    let shared = shared_browsers_dir();
    if prefer_full_browser {
        if let Ok(full_bin) =
            discover_chrome_binary_with_shared(runtime_dir, shared.as_deref(), configured, false)
        {
            return Ok(full_bin);
        }
    }
    discover_chrome_binary_with_shared(runtime_dir, shared.as_deref(), configured, headless)
}

fn discover_chrome_binary_with_shared(
    runtime_dir: &Path,
    shared_browsers_dir: Option<&Path>,
    configured: &str,
    headless: bool,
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

    // Headless mode only: a chrome-headless-shell, before any full browser. The full browser
    // in `--headless=new` is much slower and heavier (#102).
    // Managed builds under the runtime dir, then under the shared `~/.playright/browsers`
    // (where `playright install` and the automatic install put them), so an isolated daemon
    // (`PLAYRIGHT_RUNTIME_DIR`) finds the build installed for the user. The shared dir is read
    // only if it is this user's and nobody else can write it.
    if headless {
        let own = runtime_dir.join("browsers");
        if let Some(found) = find_managed_browser(&own) {
            return Ok(found);
        }
        if let Some(shared) = shared_browsers_dir
            .filter(|d| *d != own.as_path())
            .filter(|d| owned_and_private(d))
        {
            if let Some(found) = find_managed_browser(shared) {
                return Ok(found);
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

    // PATH comes after the macOS app bundles on purpose: a `chrome-headless-shell` on PATH may
    // be a project's `node_modules/.bin`, and the verified managed install should win over it.
    let path_bins: &[&str] = if headless {
        &[MANAGED_BROWSER_BIN, "google-chrome", "chromium", "chromium-browser"]
    } else {
        &["google-chrome", "chromium", "chromium-browser"]
    };
    for bin in path_bins {
        if let Some(found) = which(bin) {
            return Ok(found);
        }
    }

    Err(EngineError::coded(
        ErrorCode::EngineUnavailable,
        "no Chromium/Chrome binary found; set PLAYRIGHT_CHROME_PATH or install Google Chrome",
        false,
    ))
}

/// Resolves a named browser distribution channel (`use.channel` / `launchOptions.channel`) to an
/// installed executable path on macOS or Linux.
pub fn resolve_channel_binary(
    runtime_dir: &Path,
    channel: &str,
    headless: bool,
) -> Result<PathBuf, EngineError> {
    resolve_channel_binary_with_shared(
        runtime_dir,
        shared_browsers_dir().as_deref(),
        channel,
        headless,
    )
}

fn resolve_channel_binary_with_shared(
    runtime_dir: &Path,
    shared_browsers_dir: Option<&Path>,
    channel: &str,
    headless: bool,
) -> Result<PathBuf, EngineError> {
    let find_managed = || -> Option<PathBuf> {
        let own = runtime_dir.join("browsers");
        if let Some(found) = find_managed_browser(&own) {
            return Some(found);
        }
        if let Some(shared) = shared_browsers_dir
            .filter(|d| *d != own.as_path())
            .filter(|d| owned_and_private(d))
        {
            if let Some(found) = find_managed_browser(shared) {
                return Some(found);
            }
        }
        which(MANAGED_BROWSER_BIN)
    };

    if channel == "chromium-headless-shell" {
        if let Some(found) = find_managed() {
            return Ok(found);
        }
        return Err(EngineError::coded(
            ErrorCode::EngineUnavailable,
            "browser channel 'chromium-headless-shell' is not installed; run `playright install chromium`",
            false,
        ));
    }

    if channel == "chromium" {
        let candidates: &[&str] = if cfg!(target_os = "macos") {
            &["/Applications/Chromium.app/Contents/MacOS/Chromium"]
        } else {
            &["/usr/bin/chromium", "/usr/bin/chromium-browser"]
        };
        for c in candidates {
            let p = PathBuf::from(c);
            if p.exists() {
                return Ok(p);
            }
        }
        for bin in ["chromium", "chromium-browser"] {
            if let Some(found) = which(bin) {
                return Ok(found);
            }
        }
        if headless {
            if let Some(found) = find_managed() {
                return Ok(found);
            }
        }
        return Err(EngineError::coded(
            ErrorCode::EngineUnavailable,
            format!(
                "browser channel 'chromium' is not installed (checked: {}, PATH: chromium, chromium-browser)",
                candidates.join(", ")
            ),
            false,
        ));
    }

    let (mac_paths, linux_paths, path_bins): (&[&str], &[&str], &[&str]) = match channel {
        "chrome" => (
            &["/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"],
            &[
                "/opt/google/chrome/chrome",
                "/usr/bin/google-chrome",
                "/usr/bin/google-chrome-stable",
            ],
            &["google-chrome", "google-chrome-stable"],
        ),
        "chrome-beta" => (
            &["/Applications/Google Chrome Beta.app/Contents/MacOS/Google Chrome Beta"],
            &["/opt/google/chrome-beta/chrome", "/usr/bin/google-chrome-beta"],
            &["google-chrome-beta"],
        ),
        "chrome-dev" => (
            &["/Applications/Google Chrome Dev.app/Contents/MacOS/Google Chrome Dev"],
            &[
                "/opt/google/chrome-unstable/chrome",
                "/usr/bin/google-chrome-unstable",
                "/usr/bin/google-chrome-dev",
            ],
            &["google-chrome-unstable", "google-chrome-dev"],
        ),
        "chrome-canary" => (
            &["/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary"],
            &[
                "/opt/google/chrome-canary/chrome",
                "/usr/bin/google-chrome-canary",
            ],
            &["google-chrome-canary"],
        ),
        "msedge" => (
            &["/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"],
            &[
                "/opt/microsoft/msedge/msedge",
                "/usr/bin/microsoft-edge",
                "/usr/bin/microsoft-edge-stable",
            ],
            &["microsoft-edge", "microsoft-edge-stable"],
        ),
        "msedge-beta" => (
            &["/Applications/Microsoft Edge Beta.app/Contents/MacOS/Microsoft Edge Beta"],
            &[
                "/opt/microsoft/msedge-beta/msedge",
                "/usr/bin/microsoft-edge-beta",
            ],
            &["microsoft-edge-beta"],
        ),
        "msedge-dev" => (
            &["/Applications/Microsoft Edge Dev.app/Contents/MacOS/Microsoft Edge Dev"],
            &[
                "/opt/microsoft/msedge-dev/msedge",
                "/usr/bin/microsoft-edge-dev",
            ],
            &["microsoft-edge-dev"],
        ),
        "msedge-canary" => (
            &["/Applications/Microsoft Edge Canary.app/Contents/MacOS/Microsoft Edge Canary"],
            &[
                "/opt/microsoft/msedge-canary/msedge",
                "/usr/bin/microsoft-edge-canary",
            ],
            &["microsoft-edge-canary"],
        ),
        _ => {
            return Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                format!(
                    "unsupported browser channel '{channel}'; supported channels: {}",
                    SUPPORTED_BROWSER_CHANNELS.join(", ")
                ),
                false,
            ));
        }
    };

    let platform_paths = if cfg!(target_os = "macos") {
        mac_paths
    } else {
        linux_paths
    };
    for candidate in platform_paths {
        let p = PathBuf::from(candidate);
        if p.exists() {
            return Ok(p);
        }
    }
    for bin in path_bins {
        if let Some(found) = which(bin) {
            return Ok(found);
        }
    }

    Err(EngineError::coded(
        ErrorCode::EngineUnavailable,
        format!(
            "browser channel '{channel}' is not installed (checked: {}, PATH: {})",
            platform_paths.join(", "),
            path_bins.join(", ")
        ),
        false,
    ))
}

pub fn build_chromium_args(cfg: &ChromiumLaunchConfig) -> Vec<String> {
    // Always required for PlayRight's CDP pipe transport and isolated profile.
    let mut args = vec![
        "--remote-debugging-pipe".to_string(),
        format!("--user-data-dir={}", cfg.user_data_dir.display()),
    ];

    let loading_extensions = has_extension_args(&cfg.extra_args);
    let mut default_args = vec![
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        "--disable-sync".to_string(),
    ];
    if !loading_extensions {
        default_args.push("--disable-extensions".to_string());
        default_args.push("--disable-component-extensions-with-background-pages".to_string());
    }
    default_args.extend([
        "--disable-component-update".to_string(),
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
        // Never touch the OS password store or keychain: without a login keychain (an isolated
        // HOME, a parallel agent), macOS would show a "Keychain Not Found" dialog per launch.
        "--password-store=basic".to_string(),
        format!("--renderer-process-limit={}", cfg.renderer_process_limit),
        format!("--js-flags=--max-old-space-size={}", cfg.js_max_old_space_mb),
        format!("--force-gpu-mem-available-mb={}", cfg.gpu_mem_available_mb),
        "--disable-features=Translate,OptimizationHints,MediaRouter,DialMediaRouteProvider,InterestFeedContentSuggestions,AutofillServerCommunication,WebUIOmniboxPopup,TopChromeWebUI,PreloadTopChromeWebUI,SpareRendererForSitePerProcess".to_string(),
    ]);
    if cfg.headless && !is_headless_shell_binary(&cfg.binary_path) {
        default_args.push("--headless=new".to_string());
    }
    if !cfg.gpu {
        default_args.push("--disable-gpu".to_string());
        default_args.push("--enable-unsafe-swiftshader".to_string());
    }
    #[cfg(target_os = "macos")]
    default_args.push("--use-mock-keychain".to_string());
    #[cfg(target_os = "linux")]
    {
        default_args.push("--disable-dev-shm-usage".to_string());
        let env_bool = |key: &str| -> Option<bool> {
            let raw = std::env::var(key).ok()?;
            let trimmed = raw.trim().to_ascii_lowercase();
            if trimmed.is_empty() {
                None
            } else if matches!(trimmed.as_str(), "0" | "false" | "no" | "off") {
                Some(false)
            } else {
                Some(true)
            }
        };
        let proc_flag_eq = |path: &str, expected: &str| -> bool {
            std::fs::read_to_string(path)
                .map(|s| s.trim() == expected)
                .unwrap_or(false)
        };
        let needs_no_sandbox = if let Some(explicit) = env_bool("PLAYRIGHT_NO_SANDBOX") {
            explicit
        } else {
            let in_container = std::path::Path::new("/.dockerenv").exists()
                || std::path::Path::new("/run/.containerenv").exists()
                || std::env::var_os("KUBERNETES_SERVICE_HOST").is_some()
                || std::fs::read_to_string("/proc/self/cgroup")
                    .map(|cg| {
                        cg.contains("docker")
                            || cg.contains("containerd")
                            || cg.contains("kubepods")
                            || cg.contains("crio")
                            || cg.contains("lxc")
                    })
                    .unwrap_or(false);
            let proc_status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
            let seccomp_enforced = proc_status
                .lines()
                .any(|l| matches!(l.trim(), "Seccomp:\t2" | "Seccomp: 2"));
            let has_cap_sys_admin = proc_status.lines().any(|l| {
                l.strip_prefix("CapEff:")
                    .and_then(|rest| u64::from_str_radix(rest.trim(), 16).ok())
                    .is_some_and(|caps| (caps & (1u64 << 21)) != 0)
            });
            let is_root = unsafe { libc::geteuid() == 0 };
            is_root
                || env_bool("CI") == Some(true)
                || proc_flag_eq("/proc/sys/kernel/apparmor_restrict_unprivileged_userns", "1")
                || proc_flag_eq("/proc/sys/kernel/unprivileged_userns_clone", "0")
                || proc_flag_eq("/proc/sys/user/max_user_namespaces", "0")
                || ((in_container || !has_cap_sys_admin) && seccomp_enforced)
        };
        if needs_no_sandbox {
            default_args.push("--no-sandbox".to_string());
        }
    }

    match &cfg.ignore_default_args {
        IgnoreDefaultArgs::None => args.extend(default_args),
        IgnoreDefaultArgs::All => {}
        IgnoreDefaultArgs::Filter(ignored) => {
            for flag in default_args {
                let suppressed = ignored.iter().any(|pattern| {
                    flag == *pattern
                        || flag
                            .strip_prefix(pattern.as_str())
                            .is_some_and(|rest| rest.starts_with('='))
                });
                if !suppressed {
                    args.push(flag);
                }
            }
        }
    }

    if cfg.devtools {
        args.push("--auto-open-devtools-for-tabs".to_string());
    }
    if let Some(ref server) = cfg.proxy_server {
        if !server.is_empty() {
            args.push(format!("--proxy-server={server}"));
        }
    }
    if let Some(ref bypass) = cfg.proxy_bypass {
        if !bypass.is_empty() {
            args.push(format!("--proxy-bypass-list={bypass}"));
        }
    }
    args.extend(cfg.extra_args.iter().cloned());
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_launch_cfg() -> ChromiumLaunchConfig {
        ChromiumLaunchConfig {
            binary_path: PathBuf::from("/x/Google Chrome"),
            user_data_dir: PathBuf::from("/tmp/p"),
            headless: true,
            renderer_process_limit: 6,
            js_max_old_space_mb: 256,
            gpu_mem_available_mb: 256,
            gpu: false,
            extra_args: Vec::new(),
            ignore_default_args: IgnoreDefaultArgs::None,
            devtools: false,
            env: BTreeMap::new(),
            proxy_server: None,
            proxy_bypass: None,
            launch_timeout_ms: None,
        }
    }

    #[test]
    fn gpu_flags_follow_the_config() {
        let mut cfg = sample_launch_cfg();
        let args = build_chromium_args(&cfg);
        assert!(args.iter().any(|a| a == "--disable-gpu"), "{args:?}");
        assert!(args.iter().any(|a| a == "--enable-unsafe-swiftshader"), "{args:?}");
        cfg.gpu = true;
        let args = build_chromium_args(&cfg);
        assert!(!args.iter().any(|a| a == "--disable-gpu" || a == "--enable-unsafe-swiftshader"), "{args:?}");
    }

    #[test]
    fn chromium_never_touches_the_os_keychain() {
        let cfg = sample_launch_cfg();
        let args = build_chromium_args(&cfg);
        assert!(args.iter().any(|a| a == "--password-store=basic"), "{args:?}");
        assert_eq!(
            args.iter().any(|a| a == "--use-mock-keychain"),
            cfg!(target_os = "macos"),
            "{args:?}"
        );
    }

    #[test]
    fn launch_options_args_devtools_proxy_and_ignore_defaults() {
        let mut cfg = sample_launch_cfg();
        cfg.devtools = true;
        cfg.proxy_server = Some("http://127.0.0.1:8080".to_string());
        cfg.proxy_bypass = Some("localhost,127.0.0.1".to_string());
        cfg.extra_args = vec!["--window-size=1024,768".to_string()];
        cfg.ignore_default_args = IgnoreDefaultArgs::Filter(vec!["--mute-audio".to_string()]);
        let args = build_chromium_args(&cfg);
        assert!(args.iter().any(|a| a == "--remote-debugging-pipe"));
        assert!(!args.iter().any(|a| a == "--mute-audio"));
        assert!(args.iter().any(|a| a == "--auto-open-devtools-for-tabs"));
        assert!(args.iter().any(|a| a == "--proxy-server=http://127.0.0.1:8080"));
        assert!(args.iter().any(|a| a == "--proxy-bypass-list=localhost,127.0.0.1"));
        assert!(args.iter().any(|a| a == "--window-size=1024,768"));

        cfg.ignore_default_args = IgnoreDefaultArgs::All;
        let args_all = build_chromium_args(&cfg);
        assert!(args_all.iter().any(|a| a == "--remote-debugging-pipe"));
        assert!(args_all.iter().any(|a| a.starts_with("--user-data-dir=")));
        assert!(!args_all.iter().any(|a| a == "--no-first-run"));
        assert!(args_all.iter().any(|a| a == "--window-size=1024,768"));
    }

    #[test]
    fn extension_args_strip_disable_extensions_and_preserve_user_flags() {
        assert!(!has_extension_args(&[]));
        assert!(has_extension_args(&["--load-extension=/tmp/ext".to_string()]));
        assert!(has_extension_args(&["--load-extension".to_string(), "/tmp/ext".to_string()]));
        assert!(has_extension_args(&["--disable-extensions-except=/tmp/ext".to_string()]));
        assert!(has_extension_args(&["--disable-extensions-except".to_string()]));

        let mut cfg = sample_launch_cfg();
        let default_args = build_chromium_args(&cfg);
        assert!(default_args.iter().any(|a| a == "--disable-extensions"));
        assert!(default_args
            .iter()
            .any(|a| a == "--disable-component-extensions-with-background-pages"));

        cfg.extra_args = vec![
            "--disable-extensions-except=/tmp/my-ext".to_string(),
            "--load-extension=/tmp/my-ext".to_string(),
        ];
        let ext_args = build_chromium_args(&cfg);
        assert!(!ext_args.iter().any(|a| a == "--disable-extensions"));
        assert!(!ext_args
            .iter()
            .any(|a| a == "--disable-component-extensions-with-background-pages"));
        assert!(ext_args
            .iter()
            .any(|a| a == "--disable-extensions-except=/tmp/my-ext"));
        assert!(ext_args.iter().any(|a| a == "--load-extension=/tmp/my-ext"));
    }

    #[test]
    fn channel_resolution_rejects_unknown_and_resolves_managed_shell() {
        let base = std::env::temp_dir().join(format!("pr-chan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let err = resolve_channel_binary_with_shared(&base, None, "nonexistent-browser", true)
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidRequest);
        assert!(err.to_string().contains("unsupported browser channel"));

        let bin = fake_managed_build(&base.join("browsers"), PINNED_CHROME_HEADLESS_SHELL_VERSION);
        let resolved =
            resolve_channel_binary_with_shared(&base, None, "chromium-headless-shell", true)
                .unwrap();
        assert_eq!(resolved, bin);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn managed_browser_version_sort_prefers_numeric_latest_and_skips_staging() {
        let base = std::env::temp_dir().join(format!("pr-launch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let browsers = base.join("browsers");
        for name in [
            "chrome-headless-shell-99.0.0.0",
            "chrome-headless-shell-100.0.0.0",
            "chrome-headless-shell-139.0.7258.9",
            "chrome-headless-shell-139.0.7258.10",
            ".staging-999999",
        ] {
            let dir = browsers.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("chrome-headless-shell"), b"#!/bin/sh\n").unwrap();
        }
        let chosen =
            without_chrome_path(|| discover_chrome_binary_for_mode(&base, "auto", true).unwrap());
        assert!(
            chosen.to_string_lossy().contains("chrome-headless-shell-139.0.7258.10"),
            "expected numeric highest 139.0.7258.10, got {}",
            chosen.display()
        );
        assert!(
            parse_managed_browser_version(Path::new("chrome-headless-shell-100.0.0.0"))
                > parse_managed_browser_version(Path::new("chrome-headless-shell-99.0.0.0"))
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn managed_browser_prefers_pinned_build_and_ignores_unsafe_active_marker() {
        let base = std::env::temp_dir().join(format!("pr-launch-pin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let browsers = base.join("browsers");
        let pinned_name = format!("chrome-headless-shell-{PINNED_CHROME_HEADLESS_SHELL_VERSION}");
        for name in [pinned_name.as_str(), "chrome-headless-shell-999.0.0.0"] {
            let dir = browsers.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("chrome-headless-shell"), b"#!/bin/sh\n").unwrap();
        }
        // A marker pointing outside the browsers dir must not be followed.
        let outside = base.join("evil");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("chrome-headless-shell"), b"#!/bin/sh\n").unwrap();
        std::fs::write(
            browsers.join(ACTIVE_MANAGED_BROWSER_FILE),
            "chrome-headless-shell-../../evil\n",
        )
        .unwrap();

        let chosen =
            without_chrome_path(|| discover_chrome_binary_for_mode(&base, "auto", true).unwrap());
        assert_eq!(
            chosen,
            browsers.join(&pinned_name).join("chrome-headless-shell"),
            "pinned build must win over a newer managed build"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    fn fake_managed_build(browsers: &Path, version: &str) -> PathBuf {
        let dir = managed_browser_dir(browsers, version);
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join(MANAGED_BROWSER_BIN);
        std::fs::write(&bin, b"#!/bin/sh\n").unwrap();
        bin
    }

    fn without_chrome_path<T>(f: impl FnOnce() -> T) -> T {
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os("PLAYRIGHT_CHROME_PATH");
        unsafe {
            std::env::remove_var("PLAYRIGHT_CHROME_PATH");
        }
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        if let Some(v) = prev {
            unsafe {
                std::env::set_var("PLAYRIGHT_CHROME_PATH", v);
            }
        }
        match res {
            Ok(out) => out,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    #[test]
    fn an_isolated_runtime_dir_finds_the_build_in_the_shared_browsers_dir() {
        let base = std::env::temp_dir().join(format!("pr-launch-shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let runtime = base.join("isolated");
        std::fs::create_dir_all(&runtime).unwrap();
        let shared = base.join("home-browsers");
        let shared_bin = fake_managed_build(&shared, PINNED_CHROME_HEADLESS_SHELL_VERSION);

        let chosen = without_chrome_path(|| {
            discover_chrome_binary_with_shared(&runtime, Some(&shared), "auto", true).unwrap()
        });
        assert_eq!(chosen, shared_bin);

        // Nobody else may write the shared dir: a group/world-writable one is ignored.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
        let chosen = without_chrome_path(|| {
            discover_chrome_binary_with_shared(&runtime, Some(&shared), "auto", true)
        });
        assert!(chosen.as_ref().map_or(true, |p| *p != shared_bin), "used a 0777 shared dir");
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o700)).unwrap();

        // A build in the runtime dir itself still wins.
        let own_bin = fake_managed_build(&runtime.join("browsers"), "139.0.7258.0");
        let chosen = without_chrome_path(|| {
            discover_chrome_binary_with_shared(&runtime, Some(&shared), "auto", true).unwrap()
        });
        assert_eq!(chosen, own_bin);

        // Headed mode never picks a headless shell.
        let headed = without_chrome_path(|| {
            discover_chrome_binary_with_shared(&base.join("none"), Some(&shared), "auto", false)
        });
        // (No browser at all on this machine is fine: the point is never a headless shell.)
        assert!(
            headed.as_ref().map_or(true, |p| !is_headless_shell_binary(p)),
            "headed picked {headed:?}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn pinned_archive_hashes_follow_the_pinned_version() {
        assert_eq!(
            PINNED_CHROME_HEADLESS_SHELL_SHA256_VERSION, PINNED_CHROME_HEADLESS_SHELL_VERSION,
            "the pinned browser was bumped without its archive hashes: see PINNED_CHROME_HEADLESS_SHELL_SHA256"
        );
        for platform in ["mac-arm64", "mac-x64", "linux64", "linux-arm64"] {
            let sha = pinned_chrome_headless_shell_sha256(platform)
                .unwrap_or_else(|| panic!("no pinned hash for {platform}"));
            assert!(
                sha.len() == 64 && sha.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                "{platform}: {sha}"
            );
        }
    }

    #[test]
    fn headless_shell_binaries_are_recognised() {
        for p in [
            "/home/u/.playright/browsers/chrome-headless-shell-160.0.8195.19/chrome-headless-shell",
            "/Users/u/Library/Caches/ms-playwright/chromium_headless_shell-1255/chrome-headless-shell-mac-arm64/chrome-headless-shell",
            "/usr/local/bin/chrome-headless-shell",
        ] {
            assert!(is_headless_shell_binary(Path::new(p)), "{p}");
        }
        for p in [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/usr/bin/google-chrome",
            "/usr/bin/chromium",
        ] {
            assert!(!is_headless_shell_binary(Path::new(p)), "{p}");
        }
    }

    #[test]
    fn managed_browser_active_marker_wins_over_pinned_build() {
        let base = std::env::temp_dir().join(format!("pr-launch-active-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let browsers = base.join("browsers");
        for version in [PINNED_CHROME_HEADLESS_SHELL_VERSION, "139.0.7258.0"] {
            let dir = managed_browser_dir(&browsers, version);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(MANAGED_BROWSER_BIN), b"#!/bin/sh\n").unwrap();
        }
        std::fs::write(
            browsers.join(ACTIVE_MANAGED_BROWSER_FILE),
            "chrome-headless-shell-139.0.7258.0\n",
        )
        .unwrap();

        let chosen =
            without_chrome_path(|| discover_chrome_binary_for_mode(&base, "auto", true).unwrap());
        assert_eq!(
            chosen,
            browsers
                .join("chrome-headless-shell-139.0.7258.0")
                .join("chrome-headless-shell"),
            "the build selected by the last install must win over the pinned build"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}

